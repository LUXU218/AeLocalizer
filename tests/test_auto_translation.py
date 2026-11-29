import json
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, Mock, patch

from PySide6.QtCore import QObject, Signal

from app.backend_parts.auto_translation import AutoTranslationMixin
from core import auto_translation as auto
from core.ai.providers import AIConfig
from core.dictstore import DictStore


HOST = {"pid": 431, "creation_time": 2026, "image": r"C:\AE\AfterFX.exe",
        "fileVersion": "26.3.0.87"}
HOST_KEY = auto.host_key(HOST)
PARAM = auto.Term("param", "FX Glow", "fx-slot-01", "Glow Range")
ENUM = auto.Term("enum", "FX Glow", "fx-slot-01", "Lens Factor")


class _Backend(AutoTranslationMixin, QObject):
    toast = Signal(str, str)

    def __init__(self, root):
        super().__init__()
        self._store = DictStore()
        self._busy = False
        self._engineBusy = False
        self.engineRunning = True
        self._effect_in_scope = Mock(side_effect=lambda effect, channel, **kwargs: effect == "FX Glow")
        self._effect_scope = Mock(return_value=frozenset({"FX Glow", "S_Blur"}))
        self._read_scoped_popup = Mock(return_value={})
        self._ai_config = Mock(return_value=AIConfig(provider="ollama"))
        self._terms_for_ai = Mock(return_value={})
        self._auto_publish = Mock()
        self._run_auto = Mock()
        self._enable_auto_translation_engine = Mock()
        self._auto_restore_engine_async = Mock()
        self._init_auto_translation(root)


class AutoTranslationTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("node"), "Node.js unavailable for JSX bridge fixture")
    def test_actual_jsx_reads_all_active_layers_and_excludes_other_comps(self):
        script = Path(__file__).resolve().parents[1].joinpath("jsx", "parameter_bridge.jsx").read_text(
            encoding="utf-8")
        request = {"targetHost": {"pid": 1, "creationTime": "0000000000000001", "image": "AfterFX.exe"},
                   "action": "catalog", "readScope": "composition", "hostVersion": "26.3x87",
                   "expires": 9999999999999, "output": "result"}
        harness = """
class File {
    constructor(path) { this.path = path; this.exists = true; this.parent = {fsName: "."}; }
    open() { return true; }
    close() {}
    write(data) { if (this.path === "result") console.log(data); }
}
class ExternalObject {
    identity() { return JSON.stringify({pid: 1, creationTime: "0000000000000001", image: "AfterFX.exe"}); }
}
class CompItem {
    constructor(id, layers) { this.id = id; this.layers = layers; this.numLayers = layers.length; }
    layer(i) { return this.layers[i - 1]; }
}
const PropertyType = {PROPERTY: 1};
function value(name) { return {name, matchName: name + " id", propertyType: 1}; }
function group(values) { return {name: "Group", matchName: "group", numProperties: values.length,
                                 property: i => values[i - 1]}; }
function layer(parameters) {
    const effect = group(parameters);
    return {property: () => group([effect])};
}
const active = new CompItem(7, [layer([value("First")]), layer([group([value("Nested")])])]);
const other = new CompItem(8, [layer([value("Other composition")])]);
const app = {version: "26.3x87", project: {activeItem: active, numItems: 2,
             item: i => [active, other][i - 1], renderQueue: {rendering: false}}};
"""
        completed = subprocess.run(
            [shutil.which("node"), "-"], input=harness + script.replace("@@REQUEST@@", json.dumps(request)),
            capture_output=True, encoding="utf-8", check=True)
        result = json.loads(completed.stdout)
        self.assertEqual(result["selectionSnapshot"]["compId"], 7)
        self.assertEqual([row["name"] for row in result["parameters"]], ["First", "Group", "Nested"])

    def test_composition_accepts_only_exact_applied_menu_owner_in_same_host(self):
        with TemporaryDirectory() as root:
            path = Path(root) / "label_diagnostics.json"
            scopes = [{"effect": ENUM.effect, "parameter": ENUM.parameter, "en": ENUM.en, "source": "paint"},
                      {"effect": "Other Effect", "parameter": ENUM.parameter, "en": "Hidden Item", "source": "paint"}]
            path.write_text(json.dumps({"host": HOST, "scopes": scopes}), encoding="utf-8")
            process = MagicMock()
            process.__enter__.return_value = SimpleNamespace(pid=HOST["pid"], image=HOST["image"],
                                                              creation_time=HOST["creation_time"])
            result = {"projectToken": "token", "readScope": "composition", "selectionSnapshot": {"compId": 9},
                      "parameters": [{"id": json.dumps([PARAM.effect, PARAM.parameter]), "name": PARAM.en}] * 2}
            with patch.object(auto.proc, "list_ae_hosts", return_value=[HOST]), \
                    patch.object(auto.proc, "Process", return_value=process) as open_process, \
                    patch.object(auto.proc, "main_window", return_value=91), \
                    patch.object(auto.paramnative, "run_native", return_value=result) as relay:
                host, terms, evidence = auto.current_composition_terms(root, path)
                self.assertEqual(host, HOST_KEY)
                self.assertEqual(set(terms), {PARAM, ENUM})
                self.assertEqual(evidence.unconfirmed, 0)
                self.assertEqual(relay.call_args.kwargs["read_scope"], "composition")
                self.assertEqual(relay.call_args.kwargs["editor_hwnd"], 91)
                open_process.assert_called_once_with(HOST["pid"], write=False)
                path.write_text(json.dumps({"host": {**HOST, "creation_time": 3}, "scopes": scopes}), encoding="utf-8")
                self.assertEqual(auto.current_composition_terms(root, path), (host, [PARAM], auto.MenuEvidence()))

    def test_composition_saves_with_unreadable_legacy_statistics_layer(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            directory = Path(root) / "engine_dict"
            directory.mkdir()
            legacy = directory / "learned_dict.dat"
            corrupt = b"LXDC2 truncated"
            legacy.write_bytes(corrupt)
            excluded = auto.Term("param", "Other Effect", "other-slot-01", "Other Width")

            with patch.object(auto, "current_composition_terms",
                              return_value=(HOST_KEY, [PARAM, excluded], auto.MenuEvidence())):
                backend.translateCurrentComposition()
                work, done = backend._run_auto.call_args.args
                done(work())

            self.assertTrue(backend.autoTranslationRunning)
            self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])
            translation_done = backend._run_auto.call_args.args[1]
            translation_done(([(PARAM, "辉光范围")], ""))
            self.assertEqual(backend._store.auto_history()[0]["count"], 1)
            self.assertIn("已保存 1 条", backend.autoTranslationStatus)
            self.assertEqual(legacy.read_bytes(), corrupt)

    def test_unreadable_active_layer_exits_composition_reading_state(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            directory = Path(root) / "engine_dict"
            directory.mkdir()
            (directory / "extra_overrides.dat").write_bytes(b"LXDC2 truncated")

            with patch.object(auto, "current_composition_terms",
                              return_value=(HOST_KEY, [PARAM], auto.MenuEvidence())):
                backend.translateCurrentComposition()
                work, done = backend._run_auto.call_args.args
                done(work())

            self.assertFalse(backend.autoTranslationRunning)
            self.assertEqual(backend.autoTranslationStatus, "无法核对已保存的词典或下拉译名。")
            backend._run_auto.assert_called_once()

    def test_existing_manual_loaded_and_nontechnical_labels_are_filtered(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend._store.upsert_user("Manual Choice", "手工", locked=True)
            backend._read_scoped_popup.return_value = {ENUM.scope_key: "手填下拉"}
            def term(label, effect=PARAM.effect):
                return auto.Term("param", effect, PARAM.parameter, label)
            rows = [PARAM, ENUM, term("Manual Choice"), term("RGB"), term("0 - 100 px"),
                    term(r"C:\Long\File.txt"), term("Already Loaded"), term("Extra Label", "Excluded FX")]
            with patch("app.backend._collect_merged_layers", return_value={"Already Loaded": {"zh": "已有"}}):
                self.assertEqual(list(backend._auto_missing(rows)), [PARAM])

    def test_scope_only_saved_terms_do_not_hide_same_labels_on_other_effects(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend._effect_in_scope.side_effect = None
            backend._effect_in_scope.return_value = True
            other_param = auto.Term("param", "FX Warp", PARAM.parameter, PARAM.en)
            other_option = auto.Term("enum", PARAM.effect, "fx-slot-02", ENUM.en)
            backend._store.save_auto_batch(str(Path(root) / "store.json"), [
                (PARAM.kind, PARAM.effect, PARAM.parameter, PARAM.en, "辉光范围"),
                (ENUM.kind, ENUM.effect, ENUM.parameter, ENUM.en, "镜头系数"),
            ], "当前合成")
            with patch("app.backend._collect_merged_layers", return_value={}):
                rows = [PARAM, ENUM, other_param, other_option]
                self.assertEqual(list(backend._auto_missing(rows)), [other_param, other_option])
                backend._store.upsert_user(other_param.en, "全局锁定", locked=True)
                self.assertEqual(list(backend._auto_missing(rows)), [other_option])

    def test_menu_owner_and_count_gates_with_distinct_paint_evidence(self):
        missing_count = {"effect": ENUM.effect, "parameter": ENUM.parameter, "en": ENUM.en,
                         "source": "definition"}
        unowned = {"kind": "enum", "en": "Unassigned Label"}
        single = {"effect": PARAM.effect, "parameter": PARAM.parameter,
                  "encoding": "utf8", "capacity": 18, "options": [ENUM.en]}
        terms, evidence = auto.terms_with_options([PARAM], {
            "scopes": [missing_count], "rows": [unowned], "popup_definitions": [single]})
        self.assertEqual(terms, [PARAM])
        self.assertEqual((evidence.unowned, evidence.unconfirmed), (1, 1))
        self.assertIn("1 个下拉项尚未确认归属", evidence.note())
        self.assertIn("1 个下拉参数尚未确认完整选项", evidence.note())
        terms, _ = auto.terms_with_options([PARAM], {
            "scopes": [dict(missing_count, source="paint")]})
        self.assertEqual(set(terms), {PARAM, ENUM})

    def test_capacity_accounts_for_other_current_options_and_display_only_path(self):
        menu = auto.MenuDefinition(ENUM.effect, ENUM.parameter, (ENUM.en, "", "Other", "RGB"),
                                   "utf8", 26, False)
        self.assertTrue(menu.fits({ENUM.scope_key: "镜头系数"}))
        words = {"Other": "这是其他值"}
        self.assertFalse(menu.fits({ENUM.scope_key: "镜头系数", **words}))
        self.assertEqual(auto.MenuEvidence((menu,)).reject_unfit([(ENUM, "镜头系数")], words), {ENUM})
        shown = auto.MenuDefinition(menu.effect, menu.parameter, menu.options, menu.encoding, 18, True)
        self.assertFalse(auto.MenuEvidence((shown,)).reject_unfit([(ENUM, "镜头系数")], words))

    def test_live_profile_receipt_can_start_even_if_cached_engine_state_is_stale(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend.engineRunning = False
            status = {"mode": "on", "host": HOST}
            with patch("app.backend_parts.auto_translation.engine.control_status", return_value=status), \
                    patch("app.backend_parts.auto_translation.engine.profile_runtime_confirmed", return_value=True):
                backend._poll_auto_translation([HOST])
            self.assertEqual(backend._run_auto.call_args.kwargs["run"].mode, "probe")

    def test_background_keeps_baseline_through_script_relay_process(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._autoHost = HOST_KEY
            baseline = SimpleNamespace(roots={1: ("FX Glow", 100)}, signature=("layout",))
            backend._autoSnapshot = baseline
            relay = {**HOST, "pid": 432, "creation_time": 2027}
            backend._poll_auto_translation([HOST, relay])
            backend._poll_auto_translation([])
            backend._run_auto.assert_not_called()
            self.assertIs(backend._autoSnapshot, baseline)
            self.assertEqual(backend._autoHost, HOST_KEY)
            backend._poll_auto_translation([HOST])
            run = backend._run_auto.call_args.kwargs["run"]
            self.assertEqual(run.mode, "probe")
            self.assertIs(backend._autoSnapshot, baseline)

    def test_empty_native_scan_is_not_reported_as_tracking_known_layers(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._poll_auto_translation([HOST])
            done = backend._run_auto.call_args.args[1]
            done((SimpleNamespace(roots={}), [], auto.MenuEvidence(), set(), ""))
            self.assertIsNone(backend._autoSnapshot)
            self.assertIn("还没有确认可跟踪的效果图层", backend.autoTranslationStatus)

    def test_unreadable_new_native_roots_use_one_exact_foreground_composition_read(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._effect_in_scope.side_effect = lambda effect, channel, **kwargs: effect == "S_Blur"
            term = auto.Term("param", "S_Blur", "S_Blur-01", "Blur Width")
            snapshot = SimpleNamespace(roots={1: ("FX Glow", 5), 2: ("S_Blur", 5), 3: ("BCC", 5)},
                                       signature=("layout",), unreadable={(2, "S_Blur"), (3, "BCC")})
            with patch.object(auto, "new_effect_terms", return_value=(snapshot, [], auto.MenuEvidence())), \
                    patch.object(auto, "foreground_editor", side_effect=[False, True]) as foreground, \
                    patch.object(auto, "current_composition_terms",
                                 return_value=(HOST_KEY, [term], auto.MenuEvidence())) as relay, \
                    patch("app.backend._collect_merged_layers", return_value={}):
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())
                relay.assert_not_called()
                self.assertIn("返回 AE 前台", backend.autoTranslationStatus)

                backend._autoPollAt = 0
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())
                self.assertEqual(relay.call_args.kwargs["only_effects"], {"S_Blur"})
                self.assertEqual(relay.call_args.kwargs["only_host"], HOST_KEY)
                self.assertEqual([row["effect"] for row in backend.autoTranslationPending], ["S_Blur"])
                translation_done = backend._run_auto.call_args.args[1]
                translation_done(([], ""))
                backend._autoAttempted.clear()  # Verify the read is still one-shot even without a saved term.
                backend._autoPollAt = 0
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())
                relay.assert_called_once()
                self.assertEqual(foreground.call_count, 2)

    def test_verified_addition_waits_for_probe_and_merges_same_parameter_once(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._poll_auto_translation([HOST])
            probe_done = backend._run_auto.call_args.args[1]
            epoch = backend.auto_addition_epoch()
            backend.queue_auto_addition(epoch, HOST_KEY, "addition", [PARAM])
            backend.queue_auto_addition(epoch, HOST_KEY, "addition", [PARAM])
            self.assertEqual(backend._run_auto.call_count, 1)
            native = auto.Term("param", PARAM.effect, PARAM.parameter, "Native Alias")
            snapshot = SimpleNamespace(roots={1: ("FX Glow", 100)}, signature=("layout",))
            with patch("app.backend._collect_merged_layers", return_value={}):
                probe_done((snapshot, [native], auto.MenuEvidence(), set(), ""))
                self.assertEqual(backend._run_auto.call_count, 2)
                self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])
                translation_done = backend._run_auto.call_args.args[1]
                translation_done(([(PARAM, "辉光范围")], ""))
                self.assertEqual(backend._store.auto_history()[0]["count"], 1)
                backend._start_auto_additions(HOST_KEY, None, [native])
                self.assertEqual(backend._run_auto.call_count, 2)

    def test_unchecked_effect_receipt_does_not_enqueue_terms_or_interrupt_probe(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._poll_auto_translation([HOST])
            pending_probe = backend._autoRun
            epoch = backend.auto_addition_epoch()
            excluded = auto.Term("param", "Unchecked Effect", "slot-01", "Glow Width")
            backend.queue_auto_addition(epoch, HOST_KEY, "unchecked", [excluded])
            self.assertFalse(pending_probe.addition_received.is_set())
            self.assertFalse(backend._autoAdditionTerms)

            backend.queue_auto_addition(epoch, HOST_KEY, "checked", [excluded, PARAM])
            self.assertTrue(pending_probe.addition_received.is_set())
            self.assertEqual(list(backend._autoAdditionTerms.values()), [PARAM])
            backend._effect_in_scope.assert_called_with(PARAM.effect, "param", selected_only=True)

    def test_quick_search_receipt_only_contains_the_successfully_added_effect(self):
        from app.effect_search_window import Session, apply_effect

        process = MagicMock()
        process.__enter__.return_value = process
        process.pid, process.image, process.creation_time = HOST["pid"], HOST["image"], HOST["creation_time"]
        session = Session(process.pid, 1, auto.paramnative.target(process), SimpleNamespace(version="26.3.0.87"),
                          "project", {"layers": [{"index": 1}]})
        def row(effect, label):
            return {"id": json.dumps([effect, PARAM.parameter]), "name": label}
        result = {"changed": 1, "requestId": "verified", "parameters": [
            row(PARAM.effect, PARAM.en), row("Different effect", "Unknown label")]}
        with patch("app.effect_search_window.proc.Process", return_value=process), \
                patch("app.effect_search_window.proc.main_window", return_value=1), \
                patch("app.effect_search_window.paramnative.run_native", return_value=result) as bridge:
            applied = apply_effect(session, PARAM.effect, "qa", epoch=8)
            self.assertTrue(bridge.call_args.kwargs["collect_added_parameters"])
            self.assertEqual((applied.epoch, applied.host, applied.request_id, applied.terms),
                             (8, HOST_KEY, "verified", (PARAM,)))
            bridge.return_value = {**result, "changed": 0}
            with self.assertRaisesRegex(RuntimeError, "没有确认"):
                apply_effect(session, PARAM.effect, "qa", epoch=8)

    def test_clear_blocks_enable_and_one_shot_and_rejects_daemon_completion(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend._dictionaryClearing = True
            backend.setAutoTranslateNewEffects(True)
            backend.translateCurrentComposition()
            self.assertFalse(backend.autoTranslateNewEffects)
            backend._run_auto.assert_not_called()
            backend._dictionaryClearing = False
            del backend._run_auto
            callback = Mock()
            run = backend._auto_job("automatic")
            with patch("app.backend_parts.auto_translation.threading.Thread") as thread:
                backend._run_auto(lambda: "finished", callback, run=run, fail=Mock())
                self.assertTrue(thread.call_args.kwargs["daemon"])
                backend._invalidate_auto_translation()
                backend._auto_deliver((run, "finished", None))
            callback.assert_not_called()

    def test_same_option_text_keeps_both_scopes_and_combined_budget(self):
        second = auto.Term("enum", "FX Wipe", "fx-slot-99", ENUM.en)
        configs = []
        requests = []

        class FakeTranslator:
            def __init__(self, config, **_kwargs):
                configs.append(config.budget_usd)

            def translate(self, labels, *, contexts, on_progress):
                requests.append(contexts)
                on_progress(SimpleNamespace(done=len(labels)))
                zh = "镜头系数" if contexts[ENUM.en]["effect"] == ENUM.effect else "擦除系数"
                return SimpleNamespace(
                    progress=SimpleNamespace(cost_usd=0.2), errors=[],
                    accepted_entries=[SimpleNamespace(en=ENUM.en, used_zh=zh, zh=zh)])

        progress = Mock()
        with patch.object(auto, "Translator", FakeTranslator):
            accepted, error = auto.translate_terms(
                AIConfig(budget_usd=0.5), {}, [ENUM, second], threading.Event(), progress, Mock())
        self.assertEqual(accepted, [(ENUM, "镜头系数"), (second, "擦除系数")])
        self.assertFalse(error)
        self.assertEqual(configs, [0.5, 0.3])
        self.assertEqual([req[ENUM.en]["parameter"] for req in requests], [ENUM.parameter, second.parameter])
        self.assertEqual([call.args for call in progress.call_args_list], [(1, 2), (2, 2)])

    def test_background_baselines_then_uses_read_only_new_effect_roots(self):
        process = MagicMock()
        process.__enter__.return_value = process
        process.pid = HOST["pid"]
        process.creation_time = HOST["creation_time"]
        process.image = HOST["image"]
        process.read.side_effect = lambda addr, size: addr.to_bytes(size, "little")
        process.u64.return_value = 100
        catalog = MagicMock()
        catalog.profile = SimpleNamespace(flt_sha="flt", tdb_sha="tdb", root_vtable=1,
                                          group_vector=2, named_map=3, match_pool=4, named_tree=False,
                                          named_vector=False, display_cache=0, encoding="utf8")
        catalog.match_pool.return_value = {(root + 8).to_bytes(16, "little"): "FX Glow" for root in (1, 2, 3)}
        catalog.scan_parades.return_value = {100}
        catalog.roots.side_effect = [[1], [1, 2, 3]]
        process.u64.side_effect = lambda address: 101 if address == 3 + 32 else 100
        catalog.rows.return_value = [{"effectMatchName": PARAM.effect, "matchName": PARAM.parameter,
                                      "pfName": PARAM.en}]
        with patch.object(auto.proc, "Process", return_value=process) as open_process, \
                patch.object(auto.paramcatalog, "ParameterCatalog", return_value=catalog), \
                patch.object(auto.paramnative, "run_native") as relay:
            baseline, terms, _ = auto.new_effect_terms(HOST, "", None, None)
            self.assertFalse(terms)
            newer, terms, _ = auto.new_effect_terms(HOST, "", None, baseline)
            self.assertEqual(newer.added, {2})
            self.assertEqual(terms, [PARAM])
            catalog.rows.assert_called_once_with(roots=[2])
            catalog.scan_parades.assert_called_once_with(cancelled=None)
            relay.assert_not_called()
            self.assertTrue(all(call.kwargs == {"write": False} for call in open_process.call_args_list))
            catalog.roots.side_effect = None
            catalog.roots.return_value = [1, 2]
            catalog.rows.return_value = []
            missing, _, _ = auto.new_effect_terms(HOST, "", None, newer)
            self.assertEqual(missing.unreadable, {(2, "FX Glow")})

    def test_clear_invalidates_late_translation_from_older_generation(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            self.assertFalse(backend.autoTranslateNewEffects)
            backend.setAutoTranslateNewEffects(True)
            with patch("app.backend._collect_merged_layers", return_value={}):
                backend._auto_start(HOST_KEY, [PARAM], "新增效果")
                self.assertEqual(backend.autoTranslationPending[0]["en"], PARAM.en)
                work, done = backend._run_auto.call_args.args
                with patch.object(auto.proc, "list_ae_hosts", return_value=[HOST]), \
                        patch.object(auto, "translate_terms", return_value=([(PARAM, "辉光范围")], "")):
                    stale_response = work()
                backend._invalidate_auto_translation()
                self.assertFalse(backend.autoTranslateNewEffects)
                done(stale_response)
                self.assertFalse(backend._store.auto_history())
                backend._auto_publish.assert_not_called()

    def test_new_manual_lock_wins_before_save_and_successful_scope_is_undoable(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            with patch("app.backend._collect_merged_layers", return_value={}):
                backend._auto_start(HOST_KEY, [PARAM, ENUM], "当前合成")
                done = backend._run_auto.call_args.args[1]
                backend._store.upsert_user(PARAM.en, "本人译名", locked=True)
                done(([(PARAM, "模型译名"), (ENUM, "镜头系数")], ""))
                history = backend._store.auto_history()
                self.assertEqual(history[0]["count"], 1)
                self.assertEqual(backend._store.auto_popup_entries(), {ENUM.scope_key: "镜头系数"})
                backend.undoAutoTranslation(history[0]["id"])
                self.assertFalse(backend._store.auto_popup_entries())
                self.assertEqual(backend._store.lookup(PARAM.en).zh, "本人译名")
