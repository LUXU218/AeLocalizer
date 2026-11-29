import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import MagicMock, patch

from core import auto_translation as auto


HOST = {"pid": 431, "creation_time": 2026, "image": r"C:\AE\AfterFX.exe",
        "fileVersion": "24.1.0.78"}
PARAM = auto.Term("param", "BCC_BLUR", "BCC_BLUR-0001", "Blur Range")
OPTION = auto.Term("enum", PARAM.effect, PARAM.parameter, "Horizontal")
EXCLUDED = auto.Term("param", "S_Blur", "S_Blur-0010", "Lens Width")


class CompositionWatchTests(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.watch = auto.CompositionWatch(self.root, HOST, {PARAM.effect})
        self.addCleanup(self.watch.close)
        process = MagicMock()
        process.__enter__.return_value = process
        process.pid = HOST["pid"]
        process.creation_time = HOST["creation_time"]
        process.image = HOST["image"]
        self.open_process = self.enterContext(patch.object(auto.proc, "Process", return_value=process))
        self.find_editor = self.enterContext(patch.object(auto.proc, "main_window", return_value=71))
        self.enterContext(patch.object(auto.adapter, "get_profile", side_effect=RuntimeError("no profile")))
        self.foreground = self.enterContext(patch.object(auto.paramnative, "host_has_foreground", return_value=True))
        self.relay = self.enterContext(patch.object(auto.paramnative, "run_native", side_effect=self.start_watch))

    def start_watch(self, process, operations, **kwargs):
        self.registration = kwargs["watch"]
        self.lease = Path(self.registration["lease"])
        self.output = Path(self.registration["output"])
        self.assertTrue(self.lease.exists())
        self.report(1, [])
        return {"action": "watchEffects"}

    def report(self, sequence, terms, *, state="watching", token=None, effects=()):
        self.output.write_text(json.dumps({
            "token": token or self.registration["token"], "sequence": sequence, "state": state,
            "observedEffects": list(effects),
            "parameters": [{"id": json.dumps([term.effect, term.parameter]), "name": term.en} for term in terms],
        }), encoding="utf-8")

    def test_bootstraps_once_then_reads_scoped_rows_without_a_relay(self):
        self.foreground.return_value = False
        self.assertEqual(self.watch.sample(None), ("connecting", [], auto.MenuEvidence()))
        self.relay.assert_not_called()

        self.foreground.return_value = True
        self.assertEqual(self.watch.sample(None), ("watching", [], auto.MenuEvidence()))
        self.open_process.assert_called_once_with(HOST["pid"], write=False)
        arguments = self.relay.call_args.kwargs
        self.assertEqual(arguments["action"], "watchEffects")
        self.assertEqual(arguments["editor_hwnd"], 71)
        self.assertEqual(arguments["watch"]["effects"], [PARAM.effect])
        self.assertEqual(arguments["profile"].version, HOST["fileVersion"])

        self.foreground.return_value = False
        self.report(2, [PARAM, EXCLUDED])
        self.assertEqual(self.watch.sample(None), ("watching", [PARAM], auto.MenuEvidence()))
        self.relay.assert_called_once()

    def test_late_menu_evidence_joins_the_same_confirmed_addition(self):
        self.watch.sample(None)
        self.report(2, [PARAM])
        diagnostics = self.root / "labels.json"
        self.assertEqual(self.watch.sample(diagnostics)[1], [PARAM])
        diagnostics.write_text(json.dumps({"host": HOST, "scopes": [dict(vars(OPTION), source="paint")]}),
                               encoding="utf-8")
        self.assertEqual(set(self.watch.sample(diagnostics)[1]), {PARAM, OPTION})

        self.report(3, [], state="waiting")
        self.assertEqual(self.watch.sample(diagnostics), ("waiting", [], auto.MenuEvidence()))

    def test_confirmed_added_effect_can_supply_captions_without_parameter_rows(self):
        self.watch.sample(None)
        diagnostics = self.root / "labels.json"
        caption = auto.Term("checkbox", PARAM.effect, PARAM.parameter, "Enabled")
        unrelated = auto.Term("checkbox", EXCLUDED.effect, EXCLUDED.parameter, "Another Label")
        diagnostics.write_text(json.dumps({"host": HOST, "rows": [
            vars(caption), vars(unrelated)]}), encoding="utf-8")
        self.report(2, [], effects=[PARAM.effect, EXCLUDED.effect, None, {}])
        self.assertEqual(self.watch.sample(diagnostics)[1], [caption])
        self.report(3, [])  # Opening a composition does not enqueue its preexisting effects.
        self.assertEqual(self.watch.sample(diagnostics)[1], [])

    def test_ignores_invalid_samples_and_detects_stalled_observer(self):
        with patch.object(auto.time, "monotonic", return_value=10.0) as clock:
            self.watch.sample(None)
            self.report(3, [PARAM])
            self.assertEqual(self.watch.sample(None)[1], [PARAM])
            self.report(2, [PARAM])
            self.assertEqual(self.watch.sample(None)[1], [])
            self.report(4, [PARAM], token="earlier-watch")
            self.assertEqual(self.watch.sample(None)[1], [])
            self.output.write_text('{"token":', encoding="utf-8")
            self.assertEqual(self.watch.sample(None)[0], "connecting")
            self.report(3, [PARAM])
            clock.return_value = 23.0
            self.assertEqual(self.watch.sample(None)[0], "waiting")
            clock.return_value = 25.1
            with self.assertRaisesRegex(RuntimeError, "监测结果"):
                self.watch.sample(None)

    def test_renewal_is_throttled_and_close_cannot_restart_the_observer(self):
        self.watch.sample(None)
        with patch.object(auto.time, "monotonic", return_value=10.0) as clock, \
                patch.object(auto.os, "utime", wraps=auto.os.utime) as touch:
            self.watch.renew()
            self.watch.renew()
            touch.assert_called_once_with(self.lease, None)
            clock.return_value = 13.0
            self.watch.renew()
            self.assertEqual(touch.call_count, 2)
        self.watch.close()
        self.watch.renew()
        self.assertFalse(self.lease.exists())
        self.assertFalse(self.output.exists())
        self.assertEqual(self.watch.sample(None)[0], "connecting")
        self.relay.assert_called_once()

    def test_modal_dialog_does_not_replace_an_existing_baseline(self):
        with patch.object(auto.time, "monotonic", return_value=10.0) as clock:
            self.watch.sample(None)
            self.find_editor.side_effect = RuntimeError("AE modal dialog")
            clock.return_value = 23.0
            self.assertEqual(self.watch.sample(None)[0], "waiting")
            self.find_editor.side_effect = None
            clock.return_value = 23.05
            self.assertEqual(self.watch.sample(None)[0], "waiting")
            clock.return_value = 23.75
            self.report(2, [PARAM])
            self.assertEqual(self.watch.sample(None)[1], [PARAM])
        self.relay.assert_called_once()

    def test_reused_ae_pid_does_not_arm_a_lease(self):
        self.open_process.return_value.__enter__.return_value.creation_time -= 1
        with self.assertRaisesRegex(RuntimeError, "重新连接"):
            self.watch.sample(None)
        self.relay.assert_not_called()
        self.assertFalse((self.root / "auto-watch").exists())
