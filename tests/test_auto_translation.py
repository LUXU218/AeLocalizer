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
from core.ai.client import AIError, ChatClient, ChatResult, Usage
from core.ai.gates import run_gates
from core.ai.pipeline import BudgetExceeded, Progress, TranslateResult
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

    def test_menu_context_resolves_compact_labels_and_preserves_capacity(self):
        transition = auto.MenuDefinition("Unlisted effect", "direction",
                                         ("None", "Out", "In", "Out & In", "In & Out"), "gbk", 30, False)
        progress = auto.MenuDefinition("Another effect", "progress", ("Auto", "Pct. Done"), "gbk", 15, False)
        rows = [auto.Term("enum", m.effect, m.parameter, label)
                for m, labels in ((transition, ("In", "Out")), (progress, ("Auto", "Pct. Done")))
                for label in labels]
        menus = auto.MenuEvidence((transition, progress))
        with patch.object(auto, "Translator") as provider:
            result = auto.translate_terms(AIConfig(), {}, rows, threading.Event(), Mock(), Mock(), menus=menus)
        provider.assert_not_called()
        self.assertEqual(dict(result.accepted), dict(zip(rows, ["入", "出", "自动", "完成率"])))
        self.assertFalse(menus.reject_unfit(result.accepted, {}))
        tiny = auto.MenuEvidence((transition, auto.MenuDefinition(
            progress.effect, progress.parameter, progress.options, "utf8", 15, False)))
        self.assertEqual(tiny.reject_unfit(result.accepted, {}), set(rows[-2:]))
        stray = auto.Term("enum", transition.effect, "other-owner", "In")
        self.assertNotIn(stray, menus.contextual_labels([stray]))

    def test_numbered_labels_require_confirmation_instead_of_an_effect_whitelist(self):
        catalog = auto.Term("param", "Unlisted effect", "color8", "Color 8")
        painted = auto.Term("param", "Unlisted effect", "point9", "Point 9")
        internal = auto.Term("param", "Unlisted effect", "color9", "Color 9")
        unrelated = auto.Term("param", "Outside scope", "color11", "Color 11")
        rows = [vars(catalog), dict(vars(painted), painted=True), vars(internal),
                dict(vars(unrelated), painted=True)]
        terms, _ = auto.terms_with_options([catalog], {"rows": rows}, effects={catalog.effect})
        self.assertEqual(set(terms), {catalog, painted})
        self.assertTrue(all(row.display_verified for row in terms))
        self.assertFalse(auto.good_term(catalog))  # Name and owner alone are not evidence.
        self.assertFalse(auto.good_term(internal))
        with patch.object(auto, "Translator") as provider:
            result = auto.translate_terms(AIConfig(), {}, terms, threading.Event(), Mock(), Mock())
        provider.assert_not_called()
        self.assertEqual(dict(result.accepted), {catalog: "颜色 8", painted: "点 9"})

    def test_two_kinds_of_caption_can_share_one_control(self):
        title = auto.Term("param", "Unlisted effect", "alpha", "Source Alpha")
        checkbox = auto.Term("checkbox", title.effect, title.parameter, "Use Source Alpha")
        terms, _ = auto.terms_with_options([title], {"rows": [vars(title), vars(checkbox)]})
        self.assertEqual(set(terms), {title, checkbox})

    def test_single_auto_switch_starts_a_watch_for_existing_and_new_effects(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            self.assertFalse(backend.autoTranslateNewEffects)
            backend.setAutoTranslateNewEffects(True)
            backend = _Backend(root)
            self.assertTrue(backend.autoTranslateNewEffects)
            with patch.object(auto, "CompositionWatch") as watcher:
                backend._poll_auto_translation([HOST])
                self.assertTrue(watcher.call_args.kwargs["include_existing"])

    def test_film_damage_checkboxes_survive_a_catalog_without_native_names(self):
        effect = "BCC3Film Damage"
        rows = [auto.Term("checkbox", effect, f"{effect}-{pid}", label)
                for pid, label in [(5310480, "Color On"), (5310481, "Flicker On"),
                                   (5310488, "Shake On"), (5310494, "Grain On"),
                                   (5310478, "Dirt On"), (5310477, "Hair On"),
                                   (5310479, "Scratches On")]]
        unrelated = auto.Term("checkbox", "Other Effect", "p", "Color On")
        snapshot = {"rows": [vars(row) for row in [*rows, unrelated]]}
        terms, _ = auto.terms_with_options([], snapshot, effects={effect})
        self.assertEqual(set(terms), set(rows))
        self.assertEqual(auto.terms_with_options([], snapshot)[0], [])
        with patch.object(auto, "Translator") as provider:
            result = auto.translate_terms(AIConfig(), {}, terms, threading.Event(), Mock(), Mock())
        provider.assert_not_called()
        self.assertEqual(len(result.accepted), 7)
        self.assertFalse(result.pending)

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
            translation_done(auto.TermTranslationResult([(PARAM, "辉光范围")]))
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
        self.assertIn("1 种下拉文字尚未确认归属", evidence.note())
        self.assertIn("1 个下拉参数尚未确认完整选项", evidence.note())
        terms, _ = auto.terms_with_options([PARAM], {
            "scopes": [dict(missing_count, source="paint")]})
        self.assertEqual(set(terms), {PARAM, ENUM})

    def test_pan_and_zoom_known_labels_are_local_and_video_formats_stay_unchanged(self):
        name = "BCC Pan and Zoom"
        rows = [auto.Term("param", name, name + "-0862", "Source"),
                auto.Term("param", name, name + "-0863", "Source"),
                auto.Term("param", name, name + "-0867", "Quality"),
                auto.Term("enum", name, name + "-0854", "DVCPRO HD 1080 (1.5)"),
                auto.Term("enum", name, name + "-0854", "HDV 1080/DVCPRO HD 720 (1.33)")]
        with patch.object(auto, "Translator") as translator:
            result = auto.translate_terms(AIConfig(), {}, rows, threading.Event(), Mock(), Mock())
        translator.assert_not_called()
        self.assertEqual([zh for _, zh in result.accepted], ["来源", "来源", "品质"])
        self.assertEqual(result.pending, {})
        self.assertFalse(auto.good_term(rows[3]))
        self.assertFalse(auto.good_term(rows[4]))
        self.assertIsNone(auto.local_label(auto.Term("param", name, name + "-0999", "Source")))
        self.assertFalse(auto.keep_original(auto.Term("enum", name, name + "-0854", "D1/DV NTSC (0.9)")))

    def test_sphere_pending_labels_resolve_without_weakening_the_short_gate(self):
        effect = "BCC3Sphere"
        rows = [auto.Term("param", effect, f"{effect}-{pid}", label)
                for pid, label in [("0005", "Faces"), ("0036", "Source"),
                                   ("0055", "Source"), ("0074", "Source")]]
        with patch.object(auto, "Translator") as provider:
            result = auto.translate_terms(AIConfig(), {}, rows, threading.Event(), Mock(), Mock())
        provider.assert_not_called()
        self.assertEqual(result.accepted, list(zip(rows, ["显示面", "光源", "光源", "光源"])))
        self.assertFalse(result.pending)
        self.assertIsNone(auto.local_label(auto.Term("param", effect, effect + "-0999", "Source")))
        self.assertIsNone(auto.local_label(auto.Term("enum", effect, effect + "-0036", "Source")))
        self.assertEqual(run_gates([{"en": "Source", "zh": "源"}],
                                   contexts={"Source": {"kind": "param"}}).rejected, 1)

    def test_scoped_bcc_labels_can_translate_without_provider(self):
        rows = [
            auto.Term("param", "BCC_DUALGRADIENT", "BCC_DUALGRADIENT-1000", "Color 1"),
            auto.Term("param", "BCC4Color Choker", "BCC4Color Choker-7929862", "Red Input Black"),
            auto.Term("param", "BCC Particle Illusion", "BCC Particle Illusion-11993108", "Transform / Tracking"),
        ]
        with patch.object(auto, "Translator") as provider:
            result = auto.translate_terms(AIConfig(), {}, rows, threading.Event(), Mock(), Mock())
        provider.assert_not_called()
        self.assertEqual([zh for _, zh in result.accepted], ["颜色 1", "红色输入黑场", "变换／跟踪"])
        self.assertFalse(result.pending)
        self.assertFalse(auto.good_term(auto.Term("param", "Other", "p", "Color 1")))
        self.assertTrue(auto.good_term(auto.Term("param", "Other", "p", "Mask/Text Layer")))
        self.assertFalse(auto.good_term(auto.Term("param", "Other", "p", "folder/file.png")))
        self.assertFalse(auto.good_label("AELOC_LANGUAGE_OWNED"))

    def test_unowned_status_counts_only_labels_without_confirmed_owner(self):
        labels = ["Unknown Label", "CC05R", "Lens Factor", "Unconfirmed Definition", "Other Scope"]
        owner = {"effect": ENUM.effect, "parameter": ENUM.parameter}
        terms, evidence = auto.terms_with_options([PARAM], {
            "rows": [{"kind": "enum", "en": name} for name in labels],
            "scopes": [dict(owner, en=ENUM.en, source="paint"),
                       dict(owner, en="Unconfirmed Definition", source="definition"),
                       {"effect": "Other FX", "parameter": "p", "en": "Other Scope", "source": "paint"}],
        })
        self.assertEqual(set(terms), {PARAM, ENUM})
        self.assertEqual((evidence.unowned, evidence.unconfirmed, evidence.known_not_queued), (2, 1, 1))

    def test_language_test_markers_never_enter_automatic_terms(self):
        labels = ("1. AELOC_LANGUAGE_1", "2. AELOC_LANGUAGE_0",
                  " AELOC_LANGUAGE_1 ", "3. aeloc_language_0")
        for label in labels:
            self.assertFalse(auto.good_label(label))
        self.assertTrue(auto.good_label("Language"))
        owner = {"effect": PARAM.effect, "parameter": PARAM.parameter}
        terms, evidence = auto.terms_with_options([PARAM], {
            "rows": [{"kind": "enum", "en": label} for label in (*labels, "Unknown Label")],
            "scopes": [dict(owner, en=label, source="paint") for label in (*labels, "Left")],
            "popup_definitions": [dict(owner, options=[*labels, "Right"], encoding="utf8", capacity=100)],
        })
        self.assertEqual({term.en for term in terms}, {PARAM.en, "Left", "Right"})
        self.assertEqual(evidence.unowned, 1)
        self.assertEqual(len(evidence.definitions), 1)

    def test_verified_checkbox_captions_join_the_applied_effect_only(self):
        light_burst = "CC Light Burst 2.5"
        checkbox = auto.Term("checkbox", light_burst, light_burst + "-0005", "Halo Alpha")
        unnamed = auto.Term("checkbox", light_burst, light_burst + "-0006", "Set Color")
        regular = auto.Term("param", light_burst, light_burst + "-0003", "Ray Length")
        popup = auto.Term("param", light_burst, light_burst + "-0004", "Burst")
        option = auto.Term("enum", light_burst, popup.parameter, "Fade")
        native_alias = auto.Term("param", light_burst, checkbox.parameter, "Checkbox")
        known = lambda term: {"kind": term.kind, "effect": term.effect, "parameter": term.parameter,
                              "en": term.en, "painted": False}
        other = auto.Term("checkbox", "CC Griddler", "CC Griddler-0005", "Cut Tiles")
        terms, evidence = auto.terms_with_options([regular, native_alias, popup, option], {
            "rows": [known(checkbox), known(checkbox), known(unnamed), known(other),
                     {"kind": "checkbox", "en": "Unverified caption"},
                     dict(known(regular), painted=True), known(popup)],
        })
        self.assertEqual(set(terms), {regular, checkbox, unnamed, popup, option})
        self.assertEqual(evidence, auto.MenuEvidence())

    def test_late_checkbox_caption_is_saved_after_native_alias_was_attempted(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            alias = auto.Term("param", PARAM.effect, PARAM.parameter, "Checkbox")
            checkbox = auto.Term("checkbox", PARAM.effect, PARAM.parameter, "Halo Alpha")
            backend._autoAttempted.add(alias.automatic_key)
            rows = [{"kind": "checkbox", "effect": checkbox.effect,
                     "parameter": checkbox.parameter, "en": checkbox.en}]
            terms, menus = auto.terms_with_options([alias], {"rows": rows})
            backend._auto_start(HOST_KEY, terms, "新增效果", menus=menus)
            self.assertEqual([row["en"] for row in backend.autoTranslationPending], ["Halo Alpha"])
            done = backend._run_auto.call_args.args[1]
            done(auto.TermTranslationResult([(checkbox, "光晕透明度")]))
            self.assertEqual(backend._store.auto_param_entries(),
                             {"param\x1f" + checkbox.scope_key: "光晕透明度"})
            self.assertEqual(backend._store.auto_history()[0]["rows"][0]["kind"], "checkbox")
            self.assertFalse(backend.autoTranslationPending)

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

    def test_background_keeps_watch_during_relay_and_releases_it_when_host_leaves(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            watch = Mock()
            relay = {**HOST, "pid": 432, "creation_time": 2027}
            with patch.object(auto, "CompositionWatch", return_value=watch) as make_watch:
                backend._poll_auto_translation([HOST])
                probe = backend._autoRun
                backend._poll_auto_translation([HOST, relay])
                self.assertIs(backend._autoRun, probe)
                watch.close.assert_not_called()
                make_watch.assert_called_once()

                backend._run_auto.call_args.args[1](("watching", [], auto.MenuEvidence()))
                backend._poll_auto_translation([])
                watch.close.assert_called_once()
                self.assertIsNone(backend._autoWatch)
                self.assertIn("等待一个可确认的 AE 编辑会话", backend.autoTranslationStatus)

    def test_first_effect_on_empty_composition_is_dispatched_without_manual_read(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._effect_scope.return_value = frozenset({PARAM.effect})
            watch = Mock()
            ignored = auto.Term("param", "Excluded Effect", "slot", "Ignore Label")
            watch.sample.side_effect = [("connecting", [], auto.MenuEvidence()),
                                        ("waiting", [], auto.MenuEvidence()),
                                        ("watching", [], auto.MenuEvidence()),
                                        ("watching", [PARAM, ignored], auto.MenuEvidence()),
                                        ("watching", [PARAM, ignored], auto.MenuEvidence())]
            with (patch.object(auto, "CompositionWatch", return_value=watch) as make_watch,
                  patch.object(auto, "current_composition_terms") as manual,
                  patch("app.backend._collect_merged_layers", return_value={})):
                for expected in ("等待 AE 前台", "等待 AE 打开", "正在监听", "正在补译"):
                    backend._autoPollAt = 0
                    backend._poll_auto_translation([HOST])
                    work, done = backend._run_auto.call_args.args
                    done(work())
                    self.assertIn(expected, backend.autoTranslationStatus)

                self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])
                backend._run_auto.call_args.args[1](auto.TermTranslationResult([(PARAM, "辉光范围")]))
                backend._autoPollAt = 0
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())

                self.assertIn("已保存 1 条", backend.autoTranslationStatus)
                self.assertFalse(backend.autoTranslationRunning)
                self.assertEqual(backend._store.auto_history()[0]["rows"][0]["en"], PARAM.en)
                self.assertEqual(backend._run_auto.call_count, 6)
                make_watch.assert_called_once_with(Path(root), HOST, effects=frozenset({PARAM.effect}), include_existing=True)
                manual.assert_not_called()

    def test_failed_watch_releases_lease_and_retries_after_a_short_delay(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            failed, recovered = Mock(), Mock()
            failed.sample.side_effect = RuntimeError("AE 暂未返回监测结果")
            recovered.sample.return_value = "watching", [], auto.MenuEvidence()
            now = [10.0]
            with (patch.object(auto, "CompositionWatch", side_effect=[failed, recovered]) as make_watch,
                  patch("app.backend_parts.auto_translation.time.monotonic", side_effect=lambda: now[0])):
                backend._poll_auto_translation([HOST])
                with self.assertRaisesRegex(RuntimeError, "监测结果") as error:
                    backend._run_auto.call_args.args[0]()
                backend._run_auto.call_args.kwargs["fail"](str(error.exception))
                failed.close.assert_called_once()
                self.assertIn("暂时无法监听新增效果", backend.autoTranslationStatus)

                now[0] = 13.9
                backend._poll_auto_translation([HOST])
                make_watch.assert_called_once()
                now[0] = 14.0
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())
                self.assertEqual(make_watch.call_count, 2)
                self.assertIn("正在监听", backend.autoTranslationStatus)

    def test_scope_change_cancels_old_watch_and_ignores_its_late_result(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            old, new = Mock(), Mock()
            backend._effect_scope.return_value = frozenset({PARAM.effect})
            with patch.object(auto, "CompositionWatch", side_effect=[old, new]) as make_watch:
                backend._poll_auto_translation([HOST])
                probe, old_done = backend._autoRun, backend._run_auto.call_args.args[1]
                backend._effect_scope.return_value = frozenset({"S_Blur"})
                backend._poll_auto_translation([HOST])
                old.close.assert_called_once()
                self.assertTrue(probe.cancel.is_set())
                make_watch.assert_called_with(Path(root), HOST, effects=frozenset({"S_Blur"}), include_existing=True)
                old_done(("watching", [PARAM], auto.MenuEvidence()))
                self.assertEqual(backend._run_auto.call_count, 2)
                self.assertFalse(backend.autoTranslationPending)

                backend._effect_scope.return_value = frozenset()
                backend._poll_auto_translation([HOST])
                new.close.assert_called_once()
                self.assertIn("勾选要补译的插件", backend.autoTranslationStatus)

    def test_manual_read_keeps_watch_lease_and_disabling_releases_it(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            watch = Mock()
            watch.sample.return_value = "watching", [], auto.MenuEvidence()
            backend.setAutoTranslateNewEffects(True)
            with patch.object(auto, "CompositionWatch", return_value=watch):
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                backend.translateCurrentComposition()
                self.assertEqual(backend._autoQueued, "composition")
                backend._busy = True
                done(work())
                self.assertEqual(backend._autoQueued, "composition")
                self.assertIsNone(backend._autoRun)
                backend._busy = False
                backend._poll_auto_translation([HOST])
                manual = backend._autoRun
                self.assertEqual(manual.mode, "composition")
                backend._poll_auto_translation([HOST])
                self.assertIs(backend._autoRun, manual)
                self.assertEqual(watch.renew.call_count, 3)
                backend.setAutoTranslateNewEffects(False)
                watch.close.assert_called_once()
                self.assertIs(backend._autoRun, manual)
                self.assertFalse(manual.cancel.is_set())

    def test_probe_completed_during_manual_translation_waits_to_send_new_terms(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            watch = Mock()
            watch.sample.return_value = "watching", [PARAM], auto.MenuEvidence()
            with (patch.object(auto, "CompositionWatch", return_value=watch),
                  patch("app.backend._collect_merged_layers", return_value={})):
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                backend._busy = True
                done(work())
                self.assertFalse(backend.autoTranslationPending)
                backend._run_auto.assert_called_once()

                backend._busy = False
                backend._autoPollAt = 0
                backend._poll_auto_translation([HOST])
                work, done = backend._run_auto.call_args.args
                done(work())
                self.assertEqual(backend._run_auto.call_count, 3)
                self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])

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
            with patch("app.backend._collect_merged_layers", return_value={}):
                probe_done(("watching", [native], auto.MenuEvidence()))
                self.assertEqual(backend._run_auto.call_count, 2)
                self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])
                translation_done = backend._run_auto.call_args.args[1]
                translation_done(auto.TermTranslationResult([(PARAM, "辉光范围")]))
                self.assertEqual(backend._store.auto_history()[0]["count"], 1)
                backend._start_auto_additions(HOST_KEY, None, [native])
                self.assertEqual(backend._run_auto.call_count, 2)

    def test_unchecked_effect_receipt_does_not_enqueue_terms(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            backend._poll_auto_translation([HOST])
            pending_probe = backend._autoRun
            epoch = backend.auto_addition_epoch()
            excluded = auto.Term("param", "Unchecked Effect", "slot-01", "Glow Width")
            backend.queue_auto_addition(epoch, HOST_KEY, "unchecked", [excluded])
            self.assertIs(backend._autoRun, pending_probe)
            self.assertFalse(backend._autoAdditionTerms)

            backend.queue_auto_addition(epoch, HOST_KEY, "checked", [excluded, PARAM])
            self.assertIs(backend._autoRun, pending_probe)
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
                return TranslateResult(
                    progress=Progress(done=len(labels), cost_usd=0.2),
                    reports=[run_gates([{"en": ENUM.en, "zh": zh}], world=None)])

        progress = Mock()
        with patch.object(auto, "Translator", FakeTranslator):
            outcome = auto.translate_terms(
                AIConfig(budget_usd=0.5), {}, [ENUM, second], threading.Event(), progress, Mock())
        self.assertEqual(outcome.accepted, [(ENUM, "镜头系数"), (second, "擦除系数")])
        self.assertFalse(outcome.pending)
        self.assertFalse(outcome.message)
        self.assertEqual(configs, [0.5, 0.3])
        self.assertEqual([req[ENUM.en]["parameter"] for req in requests], [ENUM.parameter, second.parameter])
        self.assertEqual([call.args for call in progress.call_args_list], [(1, 2), (2, 2)])

    def test_blocking_service_error_keeps_partial_results_and_stops_other_groups(self):
        second = auto.Term("enum", "FX Wipe", "wipe-slot-99", ENUM.en)
        detail = "翻译服务余额不足（HTTP 402）"
        blocked = TranslateResult(
            reports=[run_gates([{"en": PARAM.en, "zh": "辉光范围"}], world=None)],
            progress=Progress(done=1, message=detail), errors=["前一批存在未匹配词条", detail],
            pending={ENUM.en: detail}, blocking_status=402)
        with patch.object(auto, "Translator") as translator:
            translator.return_value.translate.return_value = blocked
            outcome = auto.translate_terms(AIConfig(), {}, [PARAM, ENUM, second],
                                           threading.Event(), Mock(), Mock())
        self.assertEqual(outcome.blocking_status, 402)
        self.assertEqual(outcome.message, detail)
        self.assertEqual(outcome.accepted, [(PARAM, "辉光范围")])
        self.assertEqual(outcome.pending, {ENUM: detail, second: detail})
        translator.assert_called_once()

    def test_budget_exception_keeps_partial_results_in_current_group(self):
        partial = TranslateResult(
            reports=[run_gates([{"en": PARAM.en, "zh": "辉光范围"}], world=None)],
            progress=Progress(done=1))
        error = BudgetExceeded("limit")
        error.result = partial
        with patch.object(auto, "Translator") as translator:
            translator.return_value.translate.side_effect = error
            outcome = auto.translate_terms(AIConfig(), {}, [PARAM, ENUM], threading.Event(), Mock(), Mock())
        self.assertEqual(outcome.accepted, [(PARAM, "辉光范围")])
        self.assertIn(ENUM, outcome.pending)
        self.assertIn("预算", outcome.message)
        self.assertFalse(outcome.service_confirmed)

    def test_service_confirmation_requires_completed_live_reply(self):
        config = AIConfig(provider="deepseek", api_key="qa", budget_usd=0.05)

        def translate(rows, cancelled=None):
            return auto.translate_terms(config, {}, rows, cancelled or threading.Event(), Mock(), Mock())

        with patch.object(auto, "Cache", return_value=auto.Cache()), patch.object(ChatClient, "chat") as chat:
            chat.return_value = ChatResult('[{"en":"Glow Range","zh":"辉光范围"}]')
            self.assertTrue(translate([PARAM]).service_confirmed)

            chat.reset_mock()
            cached = translate([PARAM])
            self.assertEqual(cached.accepted, [(PARAM, "辉光范围")])
            self.assertFalse(cached.service_confirmed)
            chat.assert_not_called()

            for failure in (AIError("", status=503), AIError("请求超时")):
                chat.side_effect = failure
                partial = translate([PARAM, ENUM])
                self.assertEqual(partial.accepted, cached.accepted)
                self.assertIn(ENUM, partial.pending)
                self.assertFalse(partial.service_confirmed)

            chat.side_effect = None
            chat.return_value = ChatResult('[{"en":"Lens Factor","zh":"镜头系数"}]',
                                           Usage(1_000_000, 1_000_000))
            over_budget = translate([ENUM])
            self.assertEqual(over_budget.accepted, [(ENUM, "镜头系数")])
            self.assertIn("预算", over_budget.message)
            self.assertFalse(over_budget.service_confirmed)

            cancelled = threading.Event()
            cancelled.set()
            self.assertFalse(translate([PARAM], cancelled).service_confirmed)

    def test_same_account_pauses_and_explicit_retry_only_sends_unsaved_selected_terms(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            detail = "翻译服务余额不足（HTTP 402）"
            backend._auto_start(HOST_KEY, [PARAM, ENUM], "新增效果")
            done = backend._run_auto.call_args.args[1]
            done(auto.TermTranslationResult([(PARAM, "辉光范围")], {ENUM: detail}, detail, 402))
            self.assertTrue(backend.autoTranslationCanRetry)
            self.assertIn("自动补译已暂停", backend.autoTranslationStatus)
            self.assertEqual(backend.autoTranslationPending[0]["reason"], detail)

            new_term = auto.Term("param", "S_Blur", "blur-slot-2", "Blur Width")
            backend._effect_in_scope.return_value = True
            backend._effect_in_scope.side_effect = None
            backend._ai_config.return_value = AIConfig(provider="ollama", model="alternate-test-model")
            backend._auto_start(HOST_KEY, [new_term], "新增效果")
            backend._run_auto.assert_called_once()
            self.assertEqual([row["en"] for row in backend.autoTranslationPending], [ENUM.en, new_term.en])

            backend._effect_in_scope.side_effect = lambda effect, *_a, **_kw: effect == ENUM.effect
            backend.retryAutoTranslation()
            work, done = backend._run_auto.call_args.args
            accepted = auto.TermTranslationResult([(ENUM, "镜头系数")], service_confirmed=True)
            with patch.object(auto.proc, "list_ae_hosts", return_value=[HOST]), \
                    patch.object(auto, "translate_terms", return_value=accepted) as translate:
                done(work())
            self.assertEqual(translate.call_args.args[2], [ENUM])
            self.assertFalse(backend.autoTranslationPending)
            self.assertFalse(backend.autoTranslationCanRetry)
            self.assertFalse(backend._autoAccountBlocks)
            self.assertEqual([batch["count"] for batch in backend.autoTranslationHistory], [1, 1])

    def test_failed_explicit_retry_leaves_account_paused_for_new_effects(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            detail = "翻译服务余额不足（HTTP 402）"
            backend._auto_start(HOST_KEY, [PARAM], "新增效果")
            backend._run_auto.call_args.args[1](auto.TermTranslationResult(
                pending={PARAM: detail}, message=detail, blocking_status=402))

            backend.retryAutoTranslation()
            work, done = backend._run_auto.call_args.args
            with patch.object(auto.proc, "list_ae_hosts", return_value=[HOST]), \
                    patch.object(ChatClient, "chat", side_effect=AIError("", status=503)) as chat:
                done(work())
            chat.assert_called_once()

            backend._auto_start(HOST_KEY, [ENUM], "新增效果")
            self.assertEqual(backend._run_auto.call_count, 2)
            self.assertIn("余额不足", backend.autoTranslationStatus)
            self.assertIn("HTTP 503", backend.autoTranslationPending[0]["reason"])
            self.assertEqual(backend.autoTranslationPending[1]["reason"], detail)

    def test_verified_recovery_updates_pending_status_without_dropping_terms(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            detail = "翻译服务余额不足（HTTP 402）"
            parameter = auto.Term("param", PARAM.effect, "fx-slot-02", "Glow Width")
            backend._auto_start(HOST_KEY, [PARAM, ENUM, parameter], "新增效果")
            backend._run_auto.call_args.args[1](auto.TermTranslationResult(
                pending={PARAM: detail, ENUM: "尚未发送。" + detail, parameter: "请求超时"},
                message=detail, blocking_status=402))

            config = backend._ai_config()
            backend._auto_service_outcome(config, 0, "完成", explicit=True)

            self.assertIn("翻译服务已恢复。待处理 3 条", backend.autoTranslationStatus)
            self.assertEqual([row["en"] for row in backend.autoTranslationPending],
                             [PARAM.en, ENUM.en, parameter.en])
            self.assertEqual([row["reason"] for row in backend.autoTranslationPending], ["", "", "请求超时"])
            self.assertTrue(backend.autoTranslationCanRetry)

    def test_pending_survives_toggle_but_is_fenced_by_a_new_host(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend.setAutoTranslateNewEffects(True)
            detail = "翻译服务余额不足（HTTP 402）"
            backend._auto_start(HOST_KEY, [PARAM], "新增效果")
            backend._run_auto.call_args.args[1](auto.TermTranslationResult(
                pending={PARAM: detail}, message=detail, blocking_status=402))
            backend.setAutoTranslateNewEffects(False)
            self.assertTrue(backend.autoTranslationCanRetry)
            backend.setAutoTranslateNewEffects(True)
            self.assertIn(detail, backend.autoTranslationStatus)
            backend._poll_auto_translation([HOST])
            self.assertEqual(backend.autoTranslationPending[0]["en"], PARAM.en)
            self.assertIn(detail, backend.autoTranslationStatus)

            replacement = {**HOST, "creation_time": 2027}
            backend._poll_auto_translation([replacement])
            self.assertFalse(backend.autoTranslationPending)
            self.assertFalse(backend.autoTranslationCanRetry)
            self.assertTrue(backend._autoAccountBlocks)

    def test_unrelated_success_keeps_prior_failed_term_and_does_not_retry_it_automatically(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            backend._auto_start(HOST_KEY, [PARAM], "新增效果")
            done = backend._run_auto.call_args.args[1]
            done(auto.TermTranslationResult(pending={PARAM: "请求超时"}))
            backend._auto_start(HOST_KEY, [PARAM], "新增效果")
            backend._run_auto.assert_called_once()
            backend._auto_start(HOST_KEY, [ENUM], "新增效果")
            done = backend._run_auto.call_args.args[1]
            done(auto.TermTranslationResult([(ENUM, "镜头系数")]))
            self.assertEqual([row["en"] for row in backend.autoTranslationPending], [PARAM.en])
            self.assertEqual(backend.autoTranslationPending[0]["reason"], "请求超时")

    def test_retry_checks_host_before_request_and_reuses_menu_capacity(self):
        with TemporaryDirectory() as root:
            backend = _Backend(root)
            menu = auto.MenuDefinition(ENUM.effect, ENUM.parameter, (ENUM.en, "Off"), "utf8", 17, False)
            backend._auto_start(HOST_KEY, [ENUM], "当前合成", menus=auto.MenuEvidence((menu,)))
            backend._run_auto.call_args.args[1](auto.TermTranslationResult(pending={ENUM: "请求超时"}))
            backend.retryAutoTranslation()
            work, done = backend._run_auto.call_args.args
            fail = backend._run_auto.call_args.kwargs["fail"]
            with patch.object(auto.proc, "list_ae_hosts", return_value=[{**HOST, "creation_time": 2027}]), \
                    patch.object(auto, "translate_terms") as translate:
                with self.assertRaisesRegex(RuntimeError, "会话已变化"):
                    work()
                translate.assert_not_called()
            fail("AE 会话已变化，本次补译已取消。")
            self.assertTrue(backend.autoTranslationCanRetry)

            backend.retryAutoTranslation()
            work, done = backend._run_auto.call_args.args
            accepted = auto.TermTranslationResult([(ENUM, "极其冗长的镜头特效选项文字")])
            with patch.object(auto.proc, "list_ae_hosts", return_value=[HOST]), \
                    patch.object(auto, "translate_terms", return_value=accepted):
                done(work())
            self.assertFalse(backend._store.auto_popup_entries())
            self.assertIn("下拉容量", backend.autoTranslationPending[0]["reason"])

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
                        patch.object(auto, "translate_terms",
                                     return_value=auto.TermTranslationResult([(PARAM, "辉光范围")])):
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
                done(auto.TermTranslationResult([(PARAM, "模型译名"), (ENUM, "镜头系数")]))
                history = backend._store.auto_history()
                self.assertEqual(history[0]["count"], 1)
                self.assertEqual(backend._store.auto_popup_entries(), {ENUM.scope_key: "镜头系数"})
                backend.undoAutoTranslation(history[0]["id"])
                self.assertFalse(backend._store.auto_popup_entries())
                self.assertEqual(backend._store.lookup(PARAM.en).zh, "本人译名")
