import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from PySide6.QtCore import QObject
from PySide6.QtGui import QGuiApplication
from PySide6.QtQml import QJSEngine

from app.backend import AppBackend
from core.enginedict import EFFECT_SCOPE_KEY, build_engine_dict
from core.inventory import ALL_CHANNELS, CH_EFFECT, CH_ENUM, CH_PARAM, Inventory, PluginGroup
from core.pipl import PluginInfo
from runtime.managed_guard import LanguageEngine
from runtime.param_draw_hook import observe_js
from runtime.popup_session import PopupSession


def group(group_id, label, vendor, *effect_names):
    files = [PluginInfo(name + ".aex", name + ".aex", match_name=name) for name in effect_names]
    return PluginGroup(group_id, label, vendor, files, selected=True, channels=ALL_CHANNELS)


class PluginScopeTest(unittest.TestCase):
    def test_only_checked_sapphire_groups_are_localized(self):
        backend = AppBackend.__new__(AppBackend)
        QObject.__init__(backend)
        backend._inv = Inventory(groups=[
            group("sapphire-render", "Sapphire Render", "Sapphire", "S_Posterize"),
            group("sapphire-lighting", "Sapphire Lighting", "Sapphire", "S_GlowRainbow", "Shared ID"),
            group("continuum", "Continuum", "Boris FX", "BCC_MODE", "Shared ID"),
        ])
        backend._plugin_selection_changed = mock.Mock()
        self.assertIsNone(backend._effect_scope(CH_PARAM))
        backend.selectNone()
        self.assertEqual(backend._effect_scope(CH_PARAM), frozenset())
        backend.toggleGroup("sapphire-render")
        backend.toggleGroup("sapphire-lighting")
        self.assertEqual([g.group_id for g in backend._inv.selected()],
                         ["sapphire-render", "sapphire-lighting"])
        for channel in (CH_EFFECT, CH_PARAM, CH_ENUM):
            self.assertEqual(backend._effect_scope(channel), {"S_Posterize", "S_GlowRainbow"})
            self.assertTrue(backend._effect_in_scope("S_GlowRainbow", channel))
            self.assertFalse(backend._effect_in_scope("BCC_MODE", channel))
            self.assertFalse(backend._effect_in_scope("Shared ID", channel))
            self.assertFalse(backend._effect_in_scope("", channel))
        backend.selectAll()
        self.assertIsNone(backend._effect_scope(CH_PARAM))
        self.assertEqual(backend._plugin_selection_changed.call_count, 4)

    def test_select_all_retains_manual_builtin_selection(self):
        backend = AppBackend.__new__(AppBackend)
        QObject.__init__(backend)
        sapphire = group("sapphire", "Sapphire", "Boris FX", "S_Glow")
        sapphire.selected = False
        adobe = group("effects", "Effects", "Adobe", "ADBE Fill")
        adobe.files[0].path = r"C:\AE\Plug-ins\Effects\Fill.aex"
        self.assertTrue(adobe.builtin_adobe)
        backend._inv = Inventory(groups=[sapphire, adobe])
        backend._plugin_selection_changed = mock.Mock()

        for manual_selection in (False, True):
            adobe.selected = manual_selection
            backend.selectAll()
            self.assertTrue(sapphire.selected)
            self.assertEqual(adobe.selected, manual_selection)

    def test_atomic_payload_filters_shared_words_on_real_lookup_functions(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        sapphire = "S_Posterize\x1fOpacity"
        bcc = "BCC_MODE\x1fBlend"
        exact = sapphire + "\x1fNormal"
        entries = {"Mode": "模式", "Normal": "普通", exact: "自动正常",
                   "param\x1f" + sapphire + "\x1fMode": "专属模式",
                   bcc + "\x1fNormal": "BCC 正常"}
        self.enterContext(mock.patch("core.legacy.writer.write_dat"))
        build_engine_dict(entries, str(root), effect_scope={"S_Posterize"})
        scoped_popup = root / "scoped_popup.json"
        scoped_popup.write_text(json.dumps({exact: "手动正常"}), encoding="utf-8")
        loaded, error = LanguageEngine("", str(root), str(root))._map()
        self.assertEqual(error, "")
        self.assertEqual(loaded[EFFECT_SCOPE_KEY], ["S_Posterize"])

        app = QGuiApplication.instance() or QGuiApplication([])
        js = QJSEngine(app)
        source = "var MAP = %s;\n" % json.dumps(loaded) + observe_js()
        result = js.evaluate(source + r"""
JSON.stringify([
 scopedParameterLabel('S_Posterize\x1fOpacity','Mode'),
 scopedParameterLabel('S_Posterize\x1fOther','Mode'),
 scopedParameterLabel('BCC_MODE\x1fBlend','Mode'),
 scopedParameterLabel('', 'Mode'),
 scopedPopupLabel('S_Posterize\x1fOpacity','Normal'),
 scopedPopupLabel('S_Posterize\x1fOther','Normal'),
 scopedPopupLabel('BCC_MODE\x1fBlend','Normal'),
 scopedPopupLabel('', 'Normal')]);
""")
        self.assertFalse(result.isError(), result.toString())
        self.assertEqual(json.loads(result.toString()),
                         ["专属模式", "模式", None, None, "手动正常", "普通", None, None])
        self.assertTrue(js.evaluate(r"MAP['\x1fplugin_scope'] = []; scopedPopupLabel('S_Posterize\x1fOpacity','Normal')").isNull())

    def test_classic_popup_restores_a_deselected_effect_and_empty_scope(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        popup = PopupSession(1, root, "")
        popup.encoding = "utf8"
        original = b"Normal|Other"
        effects = ("S_Posterize", "BCC_MODE")
        popup.records = [
            {"address": i + 100, "guid": str(i), "parent": i + 200,
             "pointer": i, "effectMatchName": effect, "matchName": "Blend",
             "raw": original, "original": original, "capacity": 32}
            for i, effect in enumerate(effects, 1)
        ]
        memory = {1: original + b"\0", 2: original + b"\0"}
        process = SimpleNamespace(read=lambda address, size: memory[address][:size],
                                  write_exact=lambda address, payload: memory.__setitem__(address, payload))
        popup._open = lambda: (process, {})
        popup._valid = lambda record: True
        popup._sync_persist = lambda: None
        words = {"Normal": "正常"}

        self.assertEqual(popup.apply("on", words)["changed"], 2)
        self.assertEqual(popup.apply("on", words | {EFFECT_SCOPE_KEY: [effects[0]]})["changed"], 1)
        self.assertEqual(memory, {1: "正常|Other".encode() + b"\0", 2: original + b"\0"})
        self.assertEqual(popup.apply("on", words | {EFFECT_SCOPE_KEY: []})["changed"], 1)
        self.assertEqual(memory, {1: original + b"\0", 2: original + b"\0"})
        self.assertFalse(popup.needs_restore)
