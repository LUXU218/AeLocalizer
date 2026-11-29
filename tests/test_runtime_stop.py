# -*- coding: utf-8 -*-
"""main-level STOP must wait for native drain, not just close() False."""
import importlib.util
import json
import os
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock


def _load():
    p = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                     "runtime", "managed_guard.py")
    spec = importlib.util.spec_from_file_location("managed_stop_test", p)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


class RuntimeStopTest(unittest.TestCase):
    def test_stop_waits_for_both_language_and_effect_titles(self):
        m = _load()
        safe = threading.Event()
        entered = threading.Event()
        titles_safe = threading.Event()
        detached = threading.Event()
        calls = []

        class Language:
            def __init__(self, *a):
                self.host = None
                self.draw = None
                self.popup = None
                self.mapping = {}

            def popup_activity(self, mode):
                return None

            def close(self):
                entered.set()
                calls.append(safe.is_set())
                return safe.is_set()

        class Effects:
            def __init__(self, *_args, **_kwargs):
                self.handle = mock.Mock()

            def prepare_stop(self):
                return titles_safe.is_set()

            def stop(self):
                detached.set()

        with tempfile.TemporaryDirectory(prefix="aeloc_stop_") as td:
            root = Path(td)
            out = root / "out"
            ctl = root / "control"
            ctl.mkdir()
            vals = {"DATA_ROOT": root, "RUNTIME_DIR": root, "OUT": out,
                    "CTL": ctl, "TMP": root / "tmp", "DICT": root / "dict",
                    "STOP_FLAG": root / "dict" / "STOP_NOW.flag",
                    "LOG": out / "g.log", "LOCK": out / "lock",
                    "LOCK_ID": out / "lock.json",
                    "REQ": ctl / "request.json", "ST": ctl / "status.json"}
            for k, v in vals.items():
                setattr(m, k, str(v))
            m._mutex = lambda root: 1
            m._proc_identity = lambda pid: {"pid": pid, "ctime": 1,
                                            "image": r"C:\test\python.exe"}
            m.LanguageEngine = Language
            (ctl / "request.json").write_text(json.dumps({
                "protocol": m.PROTOCOL, "mode": "stop", "gen": 1,
                "request_id": "stop-active"}), encoding="utf-8")
            result = {}

            def worker():
                result["exit"] = m.main([])

            t = threading.Thread(target=worker, daemon=True)
            with mock.patch.dict(sys.modules, {"effect_owner": SimpleNamespace(EffectOwner=Effects)}), \
                    mock.patch("core.effect_broker.BrokerServer") as broker:
                broker.return_value.start.return_value = True
                broker.return_value.stop.return_value = True
                try:
                    t.start()
                    self.assertTrue(entered.wait(2))
                    time.sleep(0.2)
                    self.assertTrue(t.is_alive(), "runtime exited before native drain safe")
                    safe.set()
                    time.sleep(0.2)
                    status = json.loads((ctl / "status.json").read_text(encoding="utf-8"))
                    self.assertEqual(status["state"], "stopping")
                    self.assertTrue(status["effect_restore_pending"])
                    self.assertFalse(detached.is_set())
                finally:
                    safe.set()
                    titles_safe.set()
                    t.join(3)
            final = json.loads((ctl / "status.json").read_text(encoding="utf-8"))
            self.assertEqual(final["state"], "stopped")
            self.assertFalse(final["pending"])
            self.assertFalse(final["effect_restore_pending"])
            self.assertFalse(final["control_ready"])
            self.assertFalse(t.is_alive())
            self.assertEqual(result.get("exit"), 0)
            self.assertGreaterEqual(len(calls), 2)
            self.assertTrue(detached.is_set())


if __name__ == "__main__":
    unittest.main(verbosity=2)
