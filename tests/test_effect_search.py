from dataclasses import replace
import json
import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch

from PySide6.QtCore import QObject, QPoint, QPointF, QRect, Property, QUrl, Qt, Signal, Slot
from PySide6.QtGui import QGuiApplication, QInputMethodEvent, QWindow
from PySide6.QtQml import QQmlApplicationEngine
from PySide6.QtQuick import QQuickItem
from PySide6.QtTest import QTest

from app.effect_search_window import EffectSearchWindow, Session, apply_effect, parse_hotkey, popup_position, remove_effect
from core.effect_search import find_effects, index_catalog


class SearchCatalogTest(unittest.TestCase):
    def setUp(self):
        effects = [
            {"matchName": "S_GlowRainbow", "displayName": "S_GlowRainbow", "category": "Sapphire Lighting"},
            {"matchName": "BCC_AMBIENT", "displayName": "BCC+ Ambient Light", "category": "Lighting"},
            {"matchName": "BCC_AMBIENT_TRANS", "displayName": "BCC+ Ambient Light", "category": "Lighting"},
            {"matchName": "CC Light Rays", "displayName": "CC Light Rays", "category": "Generate"},
        ]
        inventory = {"S_GlowRainbow": [("S_GlowRainbow", "Sapphire", "Sapphire", True)]}
        names = {"S_GlowRainbow": "S_S_彩虹辉光", "BCC+ Ambient Light": "BCC 环境光", "CC Light Rays": "光线"}
        self.catalog = index_catalog(effects, inventory, names)

    def test_search_by_title_initials_vendor_and_mixed_tokens(self):
        for query in ("彩虹辉光", "chhg", "glow rainbow", "glowrainbow", "gr", "sapphire 辉光", "boris 彩虹"):
            with self.subTest(query=query):
                result, _ = find_effects(self.catalog, query, False, [], [])[0]
                self.assertEqual(result.match, "S_GlowRainbow")
                self.assertEqual(result.chinese, "S_彩虹辉光")

    def test_duplicate_names_show_exact_identity_and_preserve_prefix(self):
        results = find_effects(self.catalog, "continuum 环境", False, [], [])
        self.assertEqual(len(results), 2)
        for effect, _ in results:
            self.assertIn(effect.match, effect.detail)
            self.assertEqual(effect.chinese, "BCC+ 环境光")
        self.assertEqual(find_effects(self.catalog, "cc lr", False, [], [])[0][0].chinese, "CC 光线")
        self.assertEqual(find_effects(self.catalog, "continuum 环境", True, [], []), [])

    def test_complete_name_excludes_unrelated_shake_results(self):
        catalog = index_catalog([
            {"matchName": "S_Shake", "displayName": "S_Shake", "category": "Sapphire Distort"},
            {"matchName": "S_DissolveShake", "displayName": "S_DissolveShake", "category": "Sapphire Transitions"},
            {"matchName": "BCC_CAMERA_SHAKE", "displayName": "BCC+Camera Shake", "category": "BCC Lens"},
        ], {}, {"S_Shake": "S_抖动"})

        for query in ("s_shake", "  Ｓ＿Ｓｈａｋｅ  ", "S_抖动"):
            with self.subTest(query=query):
                results = find_effects(catalog, query, False, [], [])
                self.assertEqual([effect.match for effect, _ in results], ["S_Shake"])

        results = find_effects(catalog, "shake", False, [], [])
        self.assertIn("BCC_CAMERA_SHAKE", [effect.match for effect, _ in results])
        self.assertIn("S_DissolveShake", [effect.match for effect, _ in results])

    def test_complete_name_keeps_true_duplicates_but_internal_name_can_disambiguate(self):
        results = find_effects(self.catalog, "BCC+  AMBIENT LIGHT", False, [], [])
        self.assertEqual([effect.match for effect, _ in results], ["BCC_AMBIENT", "BCC_AMBIENT_TRANS"])
        self.assertEqual([effect.version_label for effect, _ in results], ["", ""])
        results = find_effects(self.catalog, "bcc_ambient_trans", False, [], [])
        self.assertEqual([effect.match for effect, _ in results], ["BCC_AMBIENT_TRANS"])

    def test_unique_legacy_alias_keeps_locked_title_and_effect_identity(self):
        effects = [
            {"matchName": "BCC_INFRARED", "displayName": "BCC+Infrared", "category": "BCC Stylize"},
            {"matchName": "BCC_COLORINFRARED", "displayName": "BCC+Color Infrared", "category": "BCC Stylize"},
            {"matchName": "ADBE Infrared", "displayName": "Infrared", "category": "Stylize"},
            {"matchName": "S_Blur", "displayName": "S_Blur", "category": "Sapphire Blur+Sharpen"},
        ]
        names = {" BCC+Infrared": "BCC+红外", " s_blur ": "S_自定义模糊"}
        catalog = index_catalog(effects, {}, names)
        by_match = {effect.match: effect for effect in catalog}
        self.assertEqual(by_match["BCC_INFRARED"].chinese, "BCC+红外")
        self.assertEqual(by_match["S_Blur"].chinese, "S_自定义模糊")
        self.assertEqual(by_match["BCC_COLORINFRARED"].chinese, "")
        self.assertEqual(by_match["ADBE Infrared"].chinese, "")
        for query in ("BCC+红外", "BCC+Infrared", "BCC_INFRARED"):
            self.assertEqual([effect.match for effect, _ in find_effects(catalog, query, False, [], [])],
                             ["BCC_INFRARED"])

    def test_exact_match_id_has_priority_over_legacy_alias(self):
        effects = [{"matchName": "BCC_INFRARED", "displayName": "BCC+Infrared", "category": "BCC Stylize"}]
        names = {" bcc+infrared ": "BCC+别名红外"}
        translated, = index_catalog(effects, {}, {**names, "BCC_INFRARED": "BCC+原标识红外"})
        self.assertEqual(translated.chinese, "BCC+原标识红外")
        unresolved, = index_catalog(effects, {}, {**names, " BCC+Infrared": "BCC+另一译名"})
        self.assertEqual(unresolved.chinese, "")

    def test_localized_adobe_unsharp_does_not_borrow_the_bcc_title(self):
        catalog = index_catalog([
            {"matchName": "BCC3Unsharp Mask", "displayName": "BCC Unsharp Mask", "category": "BCC Blur"},
            {"matchName": "ADBE Unsharp Mask2", "displayName": "钝化蒙版", "category": "模糊和锐化"},
            {"matchName": "ADBE Unsharp Mask", "displayName": "钝化蒙版", "category": "_Obsolete"},
        ], {"BCC3Unsharp Mask": [("BCC Unsharp Mask", "Boris FX", "Continuum", True)]},
            {"BCC Unsharp Mask": "BCC 钝化蒙版"})

        for query in ("BCC Unsharp Mask", "BCC 钝化蒙版", "bccu"):
            with self.subTest(query=query):
                effects = [effect for effect, _ in find_effects(catalog, query, False, [], [])]
                self.assertEqual([effect.match for effect in effects], ["BCC3Unsharp Mask"])
                self.assertIn("Continuum", effects[0].detail)

        for query in ("钝化蒙版", "Unsharp Mask"):
            with self.subTest(query=query):
                effects = [effect for effect, _ in find_effects(catalog, query, False, [], [])]
                self.assertEqual([effect.match for effect in effects], ["ADBE Unsharp Mask2", "ADBE Unsharp Mask"])
                self.assertEqual([effect.english for effect in effects], ["Unsharp Mask", "Unsharp Mask"])
                self.assertEqual([effect.chinese for effect in effects], ["钝化蒙版", "钝化蒙版"])
                self.assertTrue(all("Adobe 内置" in effect.detail and "ADBE" not in effect.detail for effect in effects))
        self.assertEqual([effect.match for effect, _ in find_effects(
            catalog, "ADBE Unsharp Mask2", False, [], [],
        )], ["ADBE Unsharp Mask2"])

    def test_internal_adobe_prefix_stays_searchable_but_is_hidden_in_both_titles(self):
        catalog = index_catalog([
            {"matchName": "ADBE Sharpen", "displayName": "锐化", "category": "模糊和锐化"},
        ], {}, {"ADBE Sharpen": "ADBE 锐化"})
        for query in ("锐化", "Sharpen", "ADBE Sharpen"):
            with self.subTest(query=query):
                (effect, _), = find_effects(catalog, query, False, [], [])
                self.assertEqual((effect.match, effect.english, effect.chinese), ("ADBE Sharpen", "Sharpen", "锐化"))

    def test_median_versions_keep_their_labels_after_translation(self):
        for legacy_title in ("中间值（旧版）", "中间值", "Median (Legacy)"):
            with self.subTest(legacy_title=legacy_title):
                catalog = index_catalog([
                    {"matchName": "ADBE Median", "displayName": legacy_title, "category": "杂色和颗粒"},
                    {"matchName": "ADBE PS Median", "displayName": "Median" if legacy_title.isascii() else "中间值",
                     "category": "杂色和颗粒"},
                    {"matchName": "BCC3Median", "displayName": "BCC Median", "category": "BCC Art Looks"},
                ], {}, {})
                results = find_effects(catalog, "Median", False, [], [])
                self.assertEqual([(effect.match, effect.english, effect.version_label) for effect, _ in results], [
                    ("ADBE PS Median", "Median", "新版"), ("ADBE Median", "Median", "旧版"),
                ])
                for query in ("Median (Legacy)", "ADBE Median"):
                    self.assertEqual([effect.match for effect, _ in find_effects(catalog, query, False, [], [])],
                                     ["ADBE Median"])

    def test_version_aliases_distinguish_the_exact_chinese_title(self):
        catalog = index_catalog([
            {"matchName": "ADBE Median", "displayName": "中间值（旧版）", "category": "杂色和颗粒"},
            {"matchName": "ADBE PS Median", "displayName": "中间值", "category": "杂色和颗粒"},
        ], {}, {"Median": "中值"})
        for query, expected in (("中间值", ["ADBE PS Median", "ADBE Median"]),
                                ("中间值（旧版）", ["ADBE Median"]), ("中间值 新版", ["ADBE PS Median"])):
            with self.subTest(query=query):
                self.assertEqual([effect.match for effect, _ in find_effects(catalog, query, False, [], [])], expected)

    def test_a_third_party_legacy_category_marks_only_its_own_suite(self):
        catalog = index_catalog([
            {"matchName": "BCC Blobs Wipe", "displayName": "BCC Blobs Wipe", "category": "BCC Transitions"},
            {"matchName": "BCC Blobs WipePrTr", "displayName": "BCC Blobs Wipe", "category": "_Obsolete"},
            {"matchName": "Other Blobs", "displayName": "BCC Blobs Wipe", "category": "Transitions"},
        ], {"Other Blobs": [("BCC Blobs Wipe", "Other Vendor", "Other Suite", True)]}, {})
        self.assertEqual({effect.match: effect.version_label for effect in catalog}, {
            "BCC Blobs Wipe": "新版", "BCC Blobs WipePrTr": "旧版", "Other Blobs": "",
        })

    def test_filtered_complete_match_does_not_fall_back_to_other_effects(self):
        catalog = index_catalog([
            {"matchName": "S_Shake", "displayName": "S_Shake", "category": "Sapphire Distort"},
            {"matchName": "BCC_CAMERA_SHAKE", "displayName": "BCC+Camera Shake", "category": "BCC Lens"},
        ], {"BCC_CAMERA_SHAKE": [("BCC+Camera Shake", "Boris FX", "Continuum", True)]}, {})

        self.assertEqual(find_effects(catalog, "s_shake", True, [], []), [])
        self.assertEqual(find_effects(
            catalog, "s_shake", False, ["BCC_CAMERA_SHAKE"], [], favorites_only=True,
        ), [])

    def test_history_prioritizes_favorites_and_never_adds_unavailable_effects(self):
        hits = find_effects(self.catalog, "", False, ["BCC_AMBIENT", "missing"], ["BCC_AMBIENT", "CC Light Rays"])
        self.assertEqual([(effect.match, group) for effect, group in hits],
                         [("BCC_AMBIENT", "收藏"), ("CC Light Rays", "最近使用")])

    @unittest.skipUnless(os.name == "nt", "Windows pinyin collation")
    def test_pinyin_initials_include_characters_outside_gb2312_level_one(self):
        catalog = index_catalog([{"matchName": "Render", "displayName": "Render", "category": "Tools"}],
                                {}, {"Render": "渲染"})
        self.assertEqual(find_effects(catalog, "xr", False, [], [])[0][0].match, "Render")


class PopupPlacementTest(unittest.TestCase):
    def test_opens_next_to_the_invocation_point(self):
        area = QRect(0, 0, 1600, 880)
        self.assertEqual(popup_position(QPoint(145, 260), 456, 160, area), QPoint(155, 270))
        self.assertEqual(popup_position(QPoint(650, 705), 456, 160, area), QPoint(660, 715))

    def test_reserves_only_the_minimum_height_at_the_bottom_of_a_secondary_monitor(self):
        area = QRect(-1280, 24, 1280, 976)
        position = popup_position(QPoint(-55, 973), 456, 160.4, area)
        self.assertEqual(position, QPoint(-521, 839))
        self.assertTrue(area.contains(QRect(position.x(), position.y(), 456, 161)))


class ApplyEffectTest(unittest.TestCase):
    def setUp(self):
        self.process = MagicMock()
        self.process.pid = 765
        self.process.creation_time = 123456
        self.process.image = "C:/Adobe/AfterFX.exe"
        self.profile = SimpleNamespace(version="26.3.0.87")
        self.selection = {"compId": 10, "layers": [{"index": 1, "id": 5, "name": "Text"}]}
        from core.paramnative import target

        self.session = Session(765, 91, target(self.process), self.profile, "project", self.selection)
        self.enterContext(patch("app.effect_search_window.proc.Process", return_value=self.process))
        self.process.__enter__.return_value = self.process
        self.enterContext(patch("app.effect_search_window.proc.main_window", return_value=91))
        self.bridge = self.enterContext(patch("app.effect_search_window.paramnative.run_native", return_value={"changed": 1}))

    def test_only_exact_match_and_original_snapshot_are_sent(self):
        self.assertEqual(apply_effect(self.session, "S_Glow", "qa"), "S_Glow")
        self.bridge.assert_called_once_with(
            self.process, ["S_Glow"], action="applyEffect", timeout=10,
            profile=self.profile, data_root="qa", project_token="project", selection_snapshot=self.selection,
            editor_hwnd=91)

    def test_refuses_a_reused_pid(self):
        self.process.creation_time += 1
        with self.assertRaisesRegex(RuntimeError, "AE 已重启"):
            apply_effect(self.session, "S_Glow", "qa")
        self.bridge.assert_not_called()

    def test_failed_acknowledgement_is_not_recorded_as_applied(self):
        self.bridge.return_value = {"changed": 0, "error": "选中的图层已变化"}
        with self.assertRaisesRegex(RuntimeError, "图层已变化"):
            apply_effect(self.session, "S_Glow", "qa")

    def test_removal_sends_only_the_target_layer_stack_and_requires_a_fresh_receipt(self):
        first = {"layerIndex": 1, "effectIndex": 1, "matchName": "S_Glow", "name": "Glow"}
        target = {**first, "effectIndex": 2, "name": "Glow 2"}
        other_layer = {**first, "layerIndex": 2}
        session = replace(self.session, instances=(first, target, other_layer))
        self.bridge.return_value = {"changed": 1, "instances": [first, other_layer]}
        result = remove_effect(session, target, "qa")
        self.assertEqual(result.instances, (first, other_layer))
        self.bridge.assert_called_once_with(
            self.process, [{"layerIndex": 1, "effectIndex": 2,
                            "stack": [{"matchName": "S_Glow", "name": "Glow"},
                                      {"matchName": "S_Glow", "name": "Glow 2"}]}],
            action="removeEffect", timeout=10, profile=self.profile, data_root="qa",
            project_token="project", selection_snapshot=self.selection, editor_hwnd=91)
        self.bridge.return_value = {"changed": 1}
        with self.assertRaisesRegex(RuntimeError, "没有确认删除结果"):
            remove_effect(session, target, "qa")

    def test_plain_and_combined_shortcuts_use_windows_key_codes(self):
        self.assertEqual(parse_hotkey("Ctrl+Alt+Space"), (3, 32))
        self.assertEqual(parse_hotkey("Space"), (0, 32))
        self.assertEqual(parse_hotkey("A"), (0, 65))
        with self.assertRaises(ValueError):
            parse_hotkey("Ctrl+Ctrl+Space")


@unittest.skipUnless(shutil.which("node"), "Node.js unavailable for JSX bridge fixture")
class LayerEffectBridgeTest(unittest.TestCase):
    def setUp(self):
        template = Path(__file__).resolve().parents[1].joinpath("jsx", "parameter_bridge.jsx").read_text(encoding="utf-8")
        self.script = template.replace("@@REQUEST@@", "wire")
        self.harness = """
const receipts = [], undo = [];
const host = {pid: 1, creationTime: "0000000000000001", image: "AfterFX.exe"};
const $ = {global: {}};
function isValid(object) {
    if (object instanceof CompItem && object.invalid) throw new ReferenceError("invalid object");
    return Boolean(object && !object.invalid);
}
class File {
    constructor(path) { this.path = path; this.exists = true; this.parent = {fsName: "."}; }
    open() { return true; }
    close() {}
    write(data) { if (this.path === "result") receipts.push(JSON.parse(data)); }
}
class ExternalObject { identity() { return JSON.stringify(host); } }
class CompItem {}
const PropertyType = {PROPERTY: 1};
function layer(index, names, layerIds) {
    const effects = [];
    function remove() {
        effects.splice(effects.indexOf(this), 1);
        this.invalid = true;
        // Some indexed AE groups replace adjacent wrappers when an effect is removed.
        const remaining = effects.splice(0);
        for (const effect of remaining) {
            effect.invalid = true;
            add(effect.name);
        }
    }
    function add(name) {
        const effect = {name, matchName: "S_Glow", propertyIndex: effects.length + 1, remove};
        effects.push(effect);
        return effect;
    }
    function reference(effect) {
        function read(key) {
            if (effect.invalid) throw new ReferenceError("invalid property reference");
            return effect[key];
        }
        return {
            get invalid() { return effect.invalid; },
            get name() { return read("name"); },
            get matchName() { return read("matchName"); },
            get propertyIndex() { return read("propertyIndex"); },
            numProperties: 1,
            property() {
                if (layerState.failRead) throw new Error("parameter read failed");
                return {name: read("name") + " Parameter " + index, matchName: "S_Glow-0001",
                    propertyType: PropertyType.PROPERTY};
            },
            remove() { read("propertyIndex"); effect.remove(); }
        };
    }
    names.forEach(add);
    const layerState = {};
    const stack = {get numProperties() { return effects.length; },
        property(i) { return effects[i - 1] ? reference(effects[i - 1]) : null; },
        canAddProperty: match => match === "S_Glow", addProperty() {
            if (layerState.failAdd) throw new Error("effect add failed");
            return reference(add("Added Glow"));
        }};
    const result = {index, name: "Layer " + index, effects, state: layerState, property() { return stack; }};
    if (layerIds) result.id = index + 10;
    return result;
}
function project(file, layerIds) {
    const layers = [layer(1, ["Glow", "Glow 2"], layerIds), layer(2, ["Glow 2"], layerIds)];
    const comp = Object.assign(new CompItem(), {id: 7, selectedLayers: layers.slice(), layer: i => layers[i - 1]});
    return {activeItem: comp, numItems: 1, item: () => comp, renderQueue: {rendering: false}, file};
}
const app = {version: "26.3x87", effects: [{matchName: "S_Glow", displayName: "Glow", category: "Color"}],
    beginUndoGroup: name => undo.push(name), endUndoGroup: () => undo.push("end"),
    project: project(null, true)};
const wire = {targetHost: host, hostVersion: app.version, action: "effectSearch",
    requestId: "read-session", operations: [], expires: 9999999999999, output: "result"};
"""
        self.prepare_removal = """
const read = receipts[0];
const stack = read.instances.filter(effect => effect.layerIndex === 1);
Object.assign(wire, {action: "removeEffect", projectToken: read.projectToken,
    requestId: "remove-request", selectionSnapshot: read.selectionSnapshot,
    operations: [{layerIndex: 1, effectIndex: 2, stack}]});
"""
        self.report = """
const current = app.project.activeItem;
const effectNames = l => l.effects.map(effect => effect.name);
console.log(JSON.stringify({receipts, undo, names: [1, 2].map(i => effectNames(current.layer(i))),
    original: layers.map(effectNames)}));
"""

    def run_bridge(self, initial, mutation, prepare=None, followup=""):
        source = "\n".join((self.harness, initial, "const comp = app.project.activeItem; const layers = comp.selectedLayers.slice();",
                            self.script, prepare or self.prepare_removal, mutation, self.script, followup, self.report))
        completed = subprocess.run([shutil.which("node"), "-"], input=source, encoding="utf-8",
                                   capture_output=True, check=True)
        return json.loads(completed.stdout)

    def test_jsx_removes_one_instance_and_refuses_stale_or_ambiguous_targets(self):
        cases = (
            ("", "", "", [["Glow"], ["Glow 2"]]),
            ("", "layers[0].effects.reverse();", "图层效果已变化", [["Glow 2", "Glow"], ["Glow 2"]]),
            ("", "comp.selectedLayers.shift();", "图层已变化", [["Glow", "Glow 2"], ["Glow 2"]]),
            ("app.project.activeItem.layer(1).effects[1].name = 'Glow';", "", "名称完全相同", [["Glow", "Glow"], ["Glow 2"]]),
            ("", "layers[0].locked = true;", "请先解锁", [["Glow", "Glow 2"], ["Glow 2"]]),
        )
        for initial, mutation, error, names in cases:
            with self.subTest(mutation=initial or mutation):
                value = self.run_bridge(initial, mutation)
                read, removed = value["receipts"]
                self.assertEqual([(r["layerIndex"], r["effectIndex"]) for r in read["instances"]],
                                 [(1, 1), (1, 2), (2, 1)])
                self.assertEqual(value["names"], names)
                if error:
                    self.assertIn(error, removed["error"])
                    self.assertEqual(removed["changed"], 0)
                    self.assertEqual(value["undo"], [])
                else:
                    self.assertEqual(removed["changed"], 1)
                    self.assertEqual(value["undo"], ["删除效果", "end"])
                    self.assertEqual([r["name"] for r in removed["instances"]], ["Glow", "Glow 2"])

    def test_jsx_checks_open_project_identity_for_both_edits(self):
        apply = """
const read = receipts[0];
Object.assign(wire, {action: "applyEffect", projectToken: read.projectToken,
    requestId: "apply-request", selectionSnapshot: read.selectionSnapshot, operations: ["S_Glow"]});
"""
        original = [["Glow", "Glow 2"], ["Glow 2"]]
        projects = (
            ('wire.hostVersion = app.version = "18.2x37"; app.project = project(null, false);', False),
            ('app.project = project({fsName: "C:/qa/same.aep"}, true);', True),
        )
        for initial, has_layer_ids in projects:
            for action, prepare, edited, undo in (
                ("apply", apply, [["Glow", "Glow 2", "Added Glow"], ["Glow 2", "Added Glow"]], "添加效果"),
                ("remove", self.prepare_removal, [["Glow"], ["Glow 2"]], "删除效果"),
            ):
                for switched in (False, True):
                    with self.subTest(action=action, has_layer_ids=has_layer_ids, switched=switched):
                        switch = ""
                        if switched:
                            if has_layer_ids:
                                switch = "comp.invalid = true; "
                            switch += f"app.project = project(app.project.file, {str(has_layer_ids).lower()});"
                        value = self.run_bridge(initial, switch, prepare)
                        read, receipt = value["receipts"]
                        self.assertEqual(read["changed"], 0)
                        self.assertEqual(read["effects"], [{"matchName": "S_Glow", "displayName": "Glow", "category": "Color"}])
                        self.assertEqual(read["selectionSnapshot"]["layers"][0]["id"], 11 if has_layer_ids else None)
                        if switched:
                            self.assertEqual(receipt["changed"], 0)
                            self.assertIn("工程或合成已变化", receipt["error"])
                            self.assertEqual(value["names"], original)
                            self.assertEqual(value["original"], original)
                            self.assertEqual(value["undo"], [])
                        else:
                            self.assertEqual(receipt["changed"], 2 if action == "apply" else 1)
                            self.assertEqual(value["names"], edited)
                            self.assertEqual(value["undo"], [undo, "end"])

    def test_jsx_collects_only_new_instances_after_every_layer_was_added(self):
        apply = """
const read = receipts[0];
Object.assign(wire, {action: "applyEffect", projectToken: read.projectToken,
    requestId: "apply-request", selectionSnapshot: read.selectionSnapshot,
    operations: ["S_Glow"], collectAddedParameters: true});
"""
        added = [["Glow", "Glow 2", "Added Glow"], ["Glow 2", "Added Glow"]]
        cases = (
            ("", 2, ["Added Glow Parameter 1", "Added Glow Parameter 2"], added),
            ("wire.collectAddedParameters = false;", 2, [], added),
            ("layers[1].state.failRead = true;", 2, [], added),
            ("layers[1].state.failAdd = true;", 0, [], [["Glow", "Glow 2"], ["Glow 2"]]),
        )
        for mutation, changed, parameters, names in cases:
            with self.subTest(mutation=mutation):
                value = self.run_bridge("", mutation, apply)
                _, receipt = value["receipts"]
                self.assertEqual(receipt["changed"], changed)
                self.assertEqual("error" in receipt, changed == 0)
                self.assertEqual([row["name"] for row in receipt.get("parameters", [])], parameters)
                self.assertEqual(value["names"], names)

    def test_jsx_refuses_a_same_named_replacement_layer_without_layer_id(self):
        initial = 'wire.hostVersion = app.version = "18.2x37"; app.project = project(null, false);'
        mutation = """
const replacement = layer(1, ["Glow", "Glow 2"], false);
comp.selectedLayers[0] = replacement;
comp.layer = i => i === 1 ? replacement : layers[i - 1];
"""
        value = self.run_bridge(initial, mutation)
        _, removed = value["receipts"]
        self.assertEqual(removed["changed"], 0)
        self.assertIn("选中的图层已变化", removed["error"])
        self.assertEqual(value["names"], [["Glow", "Glow 2"], ["Glow 2"]])
        self.assertEqual(value["undo"], [])

    def test_jsx_refuses_same_named_replacement_effect_at_the_same_index(self):
        replace_effect = """
const original = layers[0].effects[1];
layers[0].effects[1] = {...original};
original.invalid = true;
"""
        value = self.run_bridge("", replace_effect)
        _, removed = value["receipts"]
        self.assertEqual(removed["changed"], 0)
        self.assertIn("图层效果已变化", removed["error"])
        self.assertEqual(value["names"], [["Glow", "Glow 2"], ["Glow 2"]])
        self.assertEqual(value["undo"], [])

    def test_jsx_refreshes_effect_references_for_consecutive_removals(self):
        prepare_second = """
const refreshed = (receipts[1].instances || []).filter(effect => effect.layerIndex === 1);
wire.requestId = "second-remove-request";
wire.operations = [{layerIndex: 1, effectIndex: 1, stack: refreshed}];
"""
        value = self.run_bridge("", "", followup="\n".join((prepare_second, self.script)))
        _, first, second = value["receipts"]
        self.assertEqual((first["changed"], second["changed"]), (1, 1))
        self.assertEqual(second["instances"], [row for row in first["instances"] if row["layerIndex"] == 2])
        self.assertEqual(value["names"], [[], ["Glow 2"]])
        self.assertEqual(value["undo"], ["删除效果", "end", "删除效果", "end"])


class SearchPreferencesTest(unittest.TestCase):
    def setUp(self):
        os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
        self.app = QGuiApplication.instance() or QGuiApplication([])
        self.root = self.enterContext(TemporaryDirectory())
        self.enterContext(patch("app.effect_search_window.ForegroundHotkey"))

    def picker(self):
        picker = EffectSearchWindow(MagicMock(), MagicMock(), ".", self.root, None)
        picker.timer.stop()
        return picker

    def test_name_order_persists_without_replacing_search_results(self):
        picker = self.picker()
        picker._effects = index_catalog(
            [{"matchName": "Shift Hue", "displayName": "Shift Hue", "category": "Color"}],
            {}, {"Shift Hue": "移动色相"},
        )
        picker.search("移动色相")
        original = picker.results

        picker.setEnglishFirst(True)
        self.assertIs(picker.results, original)
        self.assertEqual([row["match"] for row in original], ["Shift Hue"])
        picker.config.sync()
        self.assertTrue(self.picker().englishFirst)

    def test_favorites_filter_applies_before_ranking_and_combines_with_plugin_selection(self):
        picker = self.picker()
        picker._effects = index_catalog(
            [{"matchName": "Shift Hue", "displayName": "Shift Hue", "category": "Color"},
             {"matchName": "Vintage Hue", "displayName": "Vintage Hue", "category": "Color"}],
            {"Shift Hue": [("Shift Hue", "Test", "Test", True)]}, {},
        )
        picker.favorites = ["Vintage Hue"]
        picker.recent = ["Shift Hue"]
        picker.search("hue")
        self.assertEqual(len(picker.results), 2)

        picker.setFavoritesOnly(True)
        self.assertEqual([row["match"] for row in picker.results], ["Vintage Hue"])
        picker.setSelectedOnly(True)
        self.assertEqual(picker.results, [])
        picker.setSelectedOnly(False)
        picker.search("")
        self.assertEqual([(row["match"], row["group"]) for row in picker.results],
                         [("Vintage Hue", "收藏")])
        picker.config.sync()
        self.assertTrue(self.picker().favoritesOnly)

    def test_colors_have_independent_defaults_and_persist_in_the_picker_config(self):
        picker = self.picker()
        self.assertEqual((picker.themeMode, picker.accentKey), ("dark", "blue"))
        picker.setThemeMode("light")
        picker.setAccentKey("violet")
        picker.setThemeMode("inherit")
        picker.setAccentKey("invalid")
        picker.config.sync()
        reopened = self.picker()
        self.assertEqual((reopened.themeMode, reopened.accentKey), ("light", "violet"))
        picker.backend.assert_not_called()

    def test_loaded_results_expand_down_and_scroll_within_the_monitor(self):
        qml = Path(__file__).resolve().parents[1] / "app/qml"
        app = MagicMock()
        app.screenAt.side_effect = self.app.screenAt
        app.primaryScreen.side_effect = self.app.primaryScreen
        picker = EffectSearchWindow(app, MockAppearance(), qml, self.root, None)
        picker.timer.stop()
        self.addCleanup(picker.dismiss)
        area = self.app.primaryScreen().availableGeometry().adjusted(6, 6, -6, -6)
        anchor = QPoint(area.x() + 40, area.bottom() - 210)
        with patch("app.effect_search_window.QCursor.pos", return_value=anchor):
            picker.show()
        QTest.qWait(25)
        top = picker.window.position()
        empty_height = picker.window.height()
        self.assertEqual(top.y(), anchor.y() + 10)

        picker._effects = index_catalog([
            {"matchName": f"Test filter {n}", "displayName": f"Test filter {n}", "category": "Effects"}
            for n in range(20)
        ], {}, {})
        picker.search("test filter")
        QTest.qWait(30)
        view = picker.window.findChild(QQuickItem, "quickEffectResults")
        self.assertEqual(view.property("count"), 20)
        self.assertGreater(picker.window.height(), empty_height)
        self.assertEqual(picker.window.position(), top)
        self.assertLessEqual(picker.window.y() + picker.window.height(), area.bottom() + 1)
        self.assertGreater(view.property("contentHeight"), view.height())
        picker.search("test filter 2")
        QTest.qWait(25)
        self.assertEqual(view.property("count"), 1)
        self.assertEqual(picker.window.position(), top)

    def test_busy_picker_keeps_verified_relay_focus_and_hides_over_other_windows(self):
        qml = Path(__file__).resolve().parents[1] / "app/qml"
        app = MagicMock()
        app.screenAt.side_effect = self.app.screenAt
        app.primaryScreen.side_effect = self.app.primaryScreen
        backend = MockAppearance()
        backend._inv = None
        backend._live_mapping = lambda: {}
        picker = EffectSearchWindow(app, backend, qml, self.root, None)
        picker.timer.stop()
        self.addCleanup(picker.dismiss)
        other = QWindow()
        other.show()
        self.addCleanup(other.close)
        other_hwnd = int(other.winId())
        host = (765, 91)
        session = Session(*host, {"image": "C:/Adobe/AfterFX.exe"}, None, "read-session",
                          {"compId": None, "layers": []})
        def target(hwnd=None):
            foreground = hwnd if hwnd is not None else picker.hotkeys.user.GetForegroundWindow()
            return host if foreground == host[1] else None

        picker.hotkeys.target.side_effect = target

        for foreground_after_relay in ("host", "third-party-during-read", "third-party-at-completion"):
            with self.subTest(foreground_after_relay=foreground_after_relay):
                picker.hotkeys.user.SetForegroundWindow.reset_mock()
                with patch.object(picker, "_start", side_effect=lambda kind, *_: setattr(picker, "_busy", kind)):
                    picker.show(*host)
                QTest.qWait(20)
                self.assertTrue(picker.window.isActive())
                other.requestActivate()
                picker.hotkeys.user.GetForegroundWindow.return_value = host[1]
                QTest.qWait(20)
                self.assertFalse(picker.window.isActive())
                picker.timer.timeout.emit()
                self.assertTrue(picker.window.isVisible())

                if foreground_after_relay != "host":
                    picker.hotkeys.user.GetForegroundWindow.return_value = other_hwnd
                if foreground_after_relay == "third-party-during-read":
                    picker.timer.timeout.emit()
                visible_during_relay = picker.window.isVisible()

                picker._finished("load", (session, []), "")
                QTest.qWait(20)
                visible_after_relay, active_after_relay = picker.window.isVisible(), picker.window.isActive()
                picker.dismiss()
                self.assertEqual(visible_during_relay, foreground_after_relay != "third-party-during-read")
                self.assertEqual(visible_after_relay, foreground_after_relay == "host")
                self.assertEqual(active_after_relay, foreground_after_relay == "host")
                if foreground_after_relay != "host":
                    picker.hotkeys.user.SetForegroundWindow.assert_not_called()


class MockPicker(QObject):
    resultsChanged = Signal()
    nameOrderChanged = Signal()
    colorsChanged = Signal()
    opened = Signal(bool)
    hotkeyChanged = Signal()
    hotkey = Property(str, lambda self: self._hotkey, notify=hotkeyChanged)
    hotkeyConflict = Property(bool, lambda self: False, constant=True)
    selectedOnly = Property(bool, lambda self: self._selected_only, notify=resultsChanged)
    favoritesOnly = Property(bool, lambda self: self._favorites_only, notify=resultsChanged)
    layerEffects = Property(bool, lambda self: self._layer_effects, notify=resultsChanged)
    englishFirst = Property(bool, lambda self: self._english_first, notify=nameOrderChanged)
    themeMode = Property(str, lambda self: self._theme_mode, notify=colorsChanged)
    accentKey = Property(str, lambda self: self._accent_key, notify=colorsChanged)
    busy = Property(bool, lambda self: False, constant=True)
    canApply = Property(bool, lambda self: True, constant=True)
    error = Property(bool, lambda self: False, constant=True)
    status = Property(str, lambda self: "", constant=True)
    results = Property("QVariantList", lambda self: self._results, notify=resultsChanged)

    def __init__(self):
        super().__init__()
        self.applied = []
        self.removed = []
        self.dismissed = False
        self._hotkey = "Ctrl+Alt+Space"
        self._selected_only = False
        self._favorites_only = False
        self._layer_effects = False
        self._english_first = False
        self._theme_mode = "dark"
        self._accent_key = "blue"
        self.hotkey_error = ""
        self._results = [{"match": "S_Glow", "en": "S_Glow", "zh": "S_辉光",
                          "detail": "Sapphire", "group": "", "favorite": False}]

    @Slot(int, int, result=str)
    def recordHotkey(self, key, modifiers):
        return EffectSearchWindow.recordHotkey(self, key, modifiers)

    def setHotkey(self, text):
        if self.hotkey_error:
            return self.hotkey_error
        parse_hotkey(text)
        self._hotkey = text
        self.hotkeyChanged.emit()
        return ""

    @Slot(str)
    def search(self, text):
        pass

    @Slot(bool)
    def setEnglishFirst(self, value):
        self._english_first = value
        self.nameOrderChanged.emit()

    @Slot(str)
    def setThemeMode(self, value):
        self._theme_mode = value
        self.colorsChanged.emit()

    @Slot(str)
    def setAccentKey(self, value):
        self._accent_key = value
        self.colorsChanged.emit()

    @Slot(bool)
    def setFavoritesOnly(self, value):
        self._favorites_only = value
        self.resultsChanged.emit()

    @Slot(bool)
    def setSelectedOnly(self, value):
        self._selected_only = value
        self.resultsChanged.emit()

    @Slot(bool)
    def setLayerEffects(self, value):
        self._layer_effects = value
        self.resultsChanged.emit()

    @Slot(str)
    def apply(self, match):
        self.applied.append(match)

    @Slot(int)
    def removeEffect(self, row):
        self.removed.append(row)
        self._results.pop(row)
        self.resultsChanged.emit()

    @Slot()
    def dismiss(self):
        self.dismissed = True


class MockAppearance(QObject):
    colorsChanged = Signal()

    uiTheme = Property(str, lambda self: self._theme, notify=colorsChanged)
    accentKey = Property(str, lambda self: self._accent, notify=colorsChanged)
    uiFont = Property(str, lambda self: "", constant=True)
    fontScale = Property(str, lambda self: "normal", constant=True)

    def __init__(self):
        super().__init__()
        self.set_colors("light", "slate")

    def set_colors(self, theme, accent):
        self._theme, self._accent = theme, accent
        self.colorsChanged.emit()


class SearchWindowTest(unittest.TestCase):
    def setUp(self):
        os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
        self.app = QGuiApplication.instance() or QGuiApplication([])
        self.engine = QQmlApplicationEngine()
        qml = Path(__file__).resolve().parents[1] / "app/qml"
        self.engine.addImportPath(str(qml))
        self.backend, self.picker = MockAppearance(), MockPicker()
        self.engine.setInitialProperties({"picker": self.picker, "backend": self.backend})
        self.engine.load(QUrl.fromLocalFile(str(qml / "EffectSearch.qml")))
        self.assertTrue(self.engine.rootObjects())
        self.window = self.engine.rootObjects()[0]
        self.window.show()
        self.addCleanup(self.window.hide)
        self.picker.opened.emit(False)
        self.app.processEvents()

    def _click(self, name):
        button = self.window.findChild(QQuickItem, name)
        position = button.mapToScene(QPointF(button.width() / 2, button.height() / 2)).toPoint()
        QTest.mouseClick(self.window, Qt.LeftButton, Qt.NoModifier, position)

    def _click_hotkey(self):
        if not self.window.property("showingSettings"):
            self._click("quickEffectSettingsButton")
        self._click("quickEffectHotkey")
        self.assertTrue(self.window.property("recordingHotkey"))

    def test_empty_search_is_frameless_and_settings_stay_behind_the_gear(self):
        self.assertTrue(self.window.flags() & Qt.FramelessWindowHint)
        self.assertFalse(self.window.findChild(QQuickItem, "quickEffectHotkey").isVisible())
        self.picker._results = []
        self.picker.resultsChanged.emit()
        QTest.qWait(24)
        self.assertLess(self.window.height(), 108)
        self.assertFalse(self.window.findChild(QQuickItem, "quickEffectResults").isVisible())
        self.assertTrue(self.window.findChild(QQuickItem, "quickEffectOrderButton").isVisible())

        self._click("quickEffectSettingsButton")
        self.assertTrue(self.window.findChild(QQuickItem, "quickEffectSelectedOnlyToggle").isVisible())
        QTest.keyClick(self.window, Qt.Key_Escape)
        self.assertFalse(self.window.property("showingSettings"))
        self.assertFalse(self.picker.dismissed)

    def test_color_controls_in_the_gear_change_only_the_picker(self):
        self._click("quickEffectSettingsButton")
        for group, label in (("quickEffectTheme", "浅色"), ("quickEffectAccent", "紫罗兰")):
            control = self.window.findChild(QQuickItem, group)
            self.assertTrue(control.isVisible())
            row = control.childItems()[0]
            button = next(item for item in row.childItems() if item.property("text") == label)
            position = button.mapToScene(QPointF(button.width() / 2, button.height() / 2)).toPoint()
            QTest.mouseClick(self.window, Qt.LeftButton, Qt.NoModifier, position)
        self.assertEqual((self.picker.themeMode, self.picker.accentKey), ("light", "violet"))

        self.backend.set_colors("dark", "amber")
        QTest.keyClick(self.window, Qt.Key_Escape)
        QTest.qWait(25)
        theme = self.engine.singletonInstance("AeLocalizer", "Theme")
        self.assertEqual(theme.property("textPrimary").name(), "#262626")
        self.assertEqual(theme.property("accent").name(), "#7c3aed")
        self.assertEqual((self.picker.themeMode, self.picker.accentKey), ("light", "violet"))

    def test_effect_names_and_selected_row_use_the_picker_accent_while_favorites_stay_gold(self):
        self.picker._results[0]["favorite"] = True
        self.picker.resultsChanged.emit()
        QTest.qWait(25)
        view = self.window.findChild(QQuickItem, "quickEffectResults")
        row = view.property("currentItem")
        subtitle = row.findChild(QQuickItem, "quickEffectResultSubtitle")
        detail = row.findChild(QQuickItem, "quickEffectResultDetail")
        fill = row.findChild(QQuickItem, "quickEffectResultRow")
        star = row.findChild(QQuickItem, "quickEffectResultFavorite").property("contentItem")

        for mode, accent, expected in (
            ("dark", "blue", ("#7ca9ff", "#a3aab6", "#1d2e4e", "#ffd42b")),
            ("dark", "violet", ("#c4b5fd", "#a3aab6", "#2a2143", "#ffd42b")),
            ("light", "teal", ("#0f766e", "#5e626e", "#e6faf7", "#915f00")),
        ):
            with self.subTest(mode=mode, accent=accent):
                self.picker.setThemeMode(mode)
                self.picker.setAccentKey(accent)
                self.app.processEvents()
                self.assertEqual(tuple(item.property("color").name() for item in (subtitle, detail, fill, star)),
                                 expected)

    def test_record_space_and_a_combination_without_typing_shortcut_text(self):
        self._click_hotkey()
        QTest.keyPress(self.window, Qt.Key_Space)
        self.assertEqual(self.picker.hotkey, "Ctrl+Alt+Space")
        QTest.keyRelease(self.window, Qt.Key_Space)
        self.assertEqual(self.picker.hotkey, "Space")
        self.assertFalse(self.window.property("recordingHotkey"))
        self.assertEqual(self.window.findChild(QObject, "quickEffectQuery").property("text"), "")

        self._click_hotkey()
        QTest.keyClick(self.window, Qt.Key_R, Qt.ControlModifier | Qt.ShiftModifier)
        self.assertEqual(self.picker.hotkey, "Ctrl+Shift+R")
        self.assertFalse(self.window.property("recordingHotkey"))

    def test_result_title_keeps_its_width_when_only_english_is_available(self):
        self.picker._results.append({"match": "BCC_TEST", "en": "BCC+ Test Effect", "zh": "",
                                     "detail": "Continuum", "group": "", "favorite": False})
        self.picker.resultsChanged.emit()
        QTest.qWait(30)

        view = self.window.findChild(QQuickItem, "quickEffectResults")
        titles = {}
        for item in view.property("contentItem").childItems():
            label = item.findChild(QQuickItem, "quickEffectResultTitle")
            if label:
                titles[label.property("text")] = label.width()

        self.assertGreater(titles.get("S_辉光", 0), 30, titles)
        self.assertGreater(titles.get("BCC+ Test Effect", 0), 80, titles)

    def test_language_button_swaps_only_the_result_labels_and_keeps_keyboard_selection(self):
        self.picker._results.append({"match": "BCC_TEST", "en": "BCC+ Test Effect", "zh": "",
                                     "detail": "Continuum", "group": "", "favorite": False})
        self.picker.resultsChanged.emit()
        view = self.window.findChild(QQuickItem, "quickEffectResults")
        field = self.window.findChild(QQuickItem, "quickEffectQuery")
        field.setProperty("text", "glow")
        QTest.keyClick(self.window, Qt.Key_Down)
        self.assertEqual(view.property("currentIndex"), 1)

        self._click("quickEffectOrderButton")
        QTest.qWait(24)
        self.assertTrue(self.picker.englishFirst)
        self.assertEqual(field.property("text"), "glow")
        self.assertTrue(field.hasActiveFocus())
        self.assertEqual(view.property("currentIndex"), 1)
        for item in view.property("contentItem").childItems():
            title = item.findChild(QQuickItem, "quickEffectResultTitle")
            subtitle = item.findChild(QQuickItem, "quickEffectResultSubtitle")
            if title and title.property("text") == "S_Glow":
                self.assertEqual(subtitle.property("text"), "S_辉光")
                break
        else:
            self.fail("Expected an English-first bilingual result")
        QTest.keyClick(self.window, Qt.Key_Return)
        self.assertEqual(self.picker.applied, ["BCC_TEST"])

    def test_version_labels_stay_visible_across_name_order_and_select_the_correct_effect(self):
        self.picker._results = [
            {"match": match, "en": "Median", "zh": "中间值", "detail": "Adobe 内置", "group": "",
             "favorite": False, "versionLabel": version}
            for match, version in (("ADBE PS Median", "新版"), ("ADBE Median", "旧版"))
        ]
        self.picker.resultsChanged.emit()
        view = self.window.findChild(QQuickItem, "quickEffectResults")
        field = self.window.findChild(QQuickItem, "quickEffectQuery")
        field.setProperty("text", "中间值")
        QTest.keyClick(self.window, Qt.Key_Down)
        self.assertEqual(view.property("currentIndex"), 1)

        for primary in ("中间值", "Median"):
            labels = []
            QTest.qWait(24)
            for row in view.property("contentItem").childItems():
                title = row.findChild(QQuickItem, "quickEffectResultTitle")
                label = row.findChild(QQuickItem, "quickEffectResultVersion")
                if title and label and label.isVisible():
                    self.assertEqual(title.property("text"), primary)
                    self.assertGreaterEqual(label.width(), label.implicitWidth())
                    labels.append(label.property("text"))
            self.assertCountEqual(labels, ["新版", "旧版"])
            if primary == "中间值":
                self._click("quickEffectOrderButton")

        self.assertTrue(field.hasActiveFocus())
        self.assertEqual(view.property("currentIndex"), 1)
        QTest.keyClick(self.window, Qt.Key_Return)
        self.assertEqual(self.picker.applied, ["ADBE Median"])

    def test_toolbar_filters_toggle_and_return_focus_to_search(self):
        field = self.window.findChild(QQuickItem, "quickEffectQuery")
        self._click("quickEffectFavoritesFilter")
        self.assertTrue(self.picker.favoritesOnly)
        self._click("quickEffectSelectedFilter")
        self.assertTrue(self.picker.selectedOnly)
        self.assertTrue(field.hasActiveFocus())
        self._click("quickEffectFavoritesFilter")
        self.assertFalse(self.picker.favoritesOnly)

    def test_backspace_deletes_only_an_explicit_layer_row_and_requires_a_new_selection(self):
        picker, window = self.picker, self.window
        field = window.findChild(QQuickItem, "quickEffectQuery")
        view = window.findChild(QQuickItem, "quickEffectResults")
        field.setProperty("text", "glow")
        QTest.keyClick(window, Qt.Key_Backspace)
        self.assertEqual(field.property("text"), "glo")
        self.assertEqual(picker.removed, [])
        picker._results.append({**picker._results[0], "zh": "S_辉光 2"})
        picker.resultsChanged.emit()

        self._click("quickEffectLayerEffects")
        self.assertTrue(picker.layerEffects)
        self.assertEqual(window.property("selectedInstance"), -1)
        field.setProperty("text", "test")
        QTest.keyClick(window, Qt.Key_Backspace)
        self.assertEqual(field.property("text"), "tes")
        self.assertEqual(picker.removed, [])
        field.setProperty("text", "")

        QTest.keyClick(window, Qt.Key_Down)
        QTest.keyClick(window, Qt.Key_Down)
        self.assertTrue(view.hasActiveFocus())
        self.assertEqual(window.property("selectedInstance"), 1)
        QTest.keyClick(window, Qt.Key_Return)
        self.assertEqual(picker.applied, [])
        QTest.keyClick(window, Qt.Key_Backspace)
        self.assertEqual(picker.removed, [1])
        self.assertEqual(window.property("selectedInstance"), -1)
        QTest.keyClick(window, Qt.Key_Backspace)
        self.assertEqual(picker.removed, [1])
        self._click("quickEffectLayerEffects")
        self.assertFalse(picker.layerEffects)
        self.assertEqual(field.property("text"), "glo")

    def test_conflicting_shortcut_keeps_the_recording_open_until_escape(self):
        self._click_hotkey()
        self.picker.hotkey_error = "这个快捷键已被占用"
        QTest.keyClick(self.window, Qt.Key_Return)
        self.assertEqual(self.picker.hotkey, "Ctrl+Alt+Space")
        self.assertEqual(self.window.property("hotkeyError"), "这个快捷键已被占用")
        self.assertTrue(self.window.property("recordingHotkey"))
        self.assertEqual(self.picker.applied, [])

        QTest.keyClick(self.window, Qt.Key_Escape)
        self.assertFalse(self.window.property("recordingHotkey"))
        self.assertFalse(self.picker.dismissed)

    def test_preedit_and_commit_enter_are_ignored_then_next_enter_applies(self):
        app, picker, window = self.app, self.picker, self.window
        field = window.findChild(QObject, "quickEffectQuery")

        app.sendEvent(field, QInputMethodEvent("huiguang", []))
        self.assertTrue(field.property("inputMethodComposing"))
        QTest.keyClick(window, Qt.Key_Return)
        self.assertEqual(picker.applied, [])

        commit = QInputMethodEvent()
        commit.setCommitString("辉光")
        app.sendEvent(field, commit)
        self.assertFalse(field.property("inputMethodComposing"))
        QTest.keyClick(window, Qt.Key_Return)
        self.assertEqual(picker.applied, [])

        QTest.keyClick(window, Qt.Key_Return)
        self.assertEqual(picker.applied, ["S_Glow"])
        QTest.keyClick(window, Qt.Key_Escape)
        self.assertTrue(picker.dismissed)

        self.assertTrue(window.close())
        self.assertFalse(window.isVisible())
        window.show()
        self.assertTrue(window.isVisible())
