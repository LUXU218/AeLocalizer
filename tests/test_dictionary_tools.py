import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from PySide6.QtGui import QGuiApplication

from app.backend import AppBackend
from core.dictstore import DictStore
from core.enginedict import build_engine_dict
from runtime.managed_guard import LanguageEngine


class DictionaryToolsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = QGuiApplication.instance() or QGuiApplication([])

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        context = patch.multiple("app.backend", DATA_ROOT=folder.name, find_ae_installs=lambda: [])
        context.start()
        self.addCleanup(context.stop)
        self.backend = AppBackend()
        self.recovery = self.root / "dictionary-clear-undo.json"
        self.store_path = self.root / "store.json"
        self.state_path = self.root / "store-state.json"
        self.engine_path = self.root / "engine_dict"
        self.popup_path = self.engine_path / "scoped_popup.json"
        self.popup_key = "S_Glow\x1fS_Glow-0530\x1fUnion"
        self.engine_path.mkdir()
        self.popup_path.write_text(json.dumps({self.popup_key: "仅发光"}), encoding="utf-8")
        self.backend._store.upsert_user("Brightness", "亮度", locked=True)
        self.backend._store.save(str(self.store_path))
        self.backend.setAutoTranslateNewEffects(True)

    def test_replace_only_after_restore_and_restore_legacy_with_new_edits(self):
        build_engine_dict({"Brightness": "亮度"}, str(self.engine_path))
        with patch.object(self.backend, "_stop_engine") as stop:
            self.backend.clearDictionary()
            restored = stop.call_args.kwargs["on_finished"]
            self.assertFalse(self.recovery.exists())
            self.assertEqual(self.backend._store.resolve()["Brightness"].zh, "亮度")
            self.assertFalse(self.backend.autoTranslateNewEffects)
            restored(True)
        on_disk = DictStore.load(str(self.store_path))
        self.assertFalse(on_disk.include_packaged_effect_names)
        self.assertEqual(on_disk.scoped_popup_overrides, {})
        self.assertEqual(self.backend.dictionaryClearCount(), 0)
        self.assertFalse((self.engine_path / "extra_overrides.json").exists())
        self.assertFalse(self.popup_path.exists())
        self.assertTrue(self.backend.dictionaryUndoAvailable)

        reopened = AppBackend()
        self.assertEqual(reopened.dictionaryClearCount(), 0)
        self.assertFalse(reopened.autoTranslateNewEffects)
        reopened._store.upsert_user("New", "新译名", locked=True)
        reopened._store.upsert_user("Brightness", "新亮度", locked=True)
        reopened.undoClearDictionary()
        self.assertEqual(reopened._read_scoped_popup(), {self.popup_key: "仅发光"})
        self.assertEqual(reopened._store.resolve()["New"].zh, "新译名")
        self.assertEqual(reopened._store.resolve()["Brightness"].zh, "新亮度")
        self.assertTrue(reopened._store.include_packaged_effect_names)
        self.assertFalse(reopened.dictionaryUndoAvailable)

    def test_failed_native_restore_keeps_the_active_dictionary(self):
        with patch.object(self.backend, "_stop_engine", side_effect=lambda **kw: kw["on_finished"](False)):
            self.backend.clearDictionary()
        self.assertEqual(self.backend._read_scoped_popup(), {self.popup_key: "仅发光"})
        self.assertEqual(DictStore.load(str(self.store_path)).resolve()["Brightness"].zh, "亮度")
        self.assertFalse(self.recovery.exists())

    def test_failed_second_clear_keeps_current_words_and_previous_undo(self):
        replace = os.replace

        def fail_state_write(source, dest):
            if Path(dest) == self.state_path:
                raise OSError("simulated dictionary write failure")
            replace(source, dest)

        with patch.object(self.backend, "_stop_engine", side_effect=lambda **kw: kw["on_finished"](True)):
            self.backend.clearDictionary()
            self.backend._store.upsert_user("Later", "后加词条", locked=True)
            self.backend._store.save(self.store_path)
            previous = self.state_path.read_bytes()
            with patch("core.dictstore.os.replace", side_effect=fail_state_write):
                self.backend.clearDictionary()

        self.assertEqual(self.state_path.read_bytes(), previous)
        self.assertEqual(self.backend._store.lookup("Later").zh, "后加词条")
        reopened = AppBackend()
        self.assertEqual(reopened._store.lookup("Later").zh, "后加词条")
        self.assertIsNone(reopened._store.lookup("Brightness"))
        self.assertTrue(reopened.dictionaryUndoAvailable)
        with patch("core.dictstore.os.replace", side_effect=fail_state_write):
            reopened.undoClearDictionary()
        self.assertEqual(self.state_path.read_bytes(), previous)
        self.assertTrue(reopened.dictionaryUndoAvailable)
        reopened.undoClearDictionary()
        self.assertEqual(reopened._store.lookup("Brightness").zh, "亮度")
        self.assertEqual(reopened._store.lookup("Later").zh, "后加词条")
        self.assertEqual(reopened._read_scoped_popup(), {self.popup_key: "仅发光"})
        self.assertFalse(AppBackend().dictionaryUndoAvailable)

    def test_existing_trial_undo_is_consumed_even_if_old_file_cannot_be_removed(self):
        self.recovery.write_text(json.dumps(self.backend._store.snapshot()), encoding="utf-8")
        self.backend._store.remove_user("Brightness")
        self.backend._store.save(self.store_path)
        reopened = AppBackend()
        self.assertTrue(reopened.dictionaryUndoAvailable)
        with patch("pathlib.Path.unlink", side_effect=OSError("simulated in-use file")):
            reopened.undoClearDictionary()
        self.assertTrue(self.recovery.exists())
        self.assertEqual(AppBackend()._store.lookup("Brightness").zh, "亮度")
        self.assertFalse(AppBackend().dictionaryUndoAvailable)

    def test_published_scope_overrides_stale_runtime_file(self):
        build_engine_dict({self.popup_key: "新发光"}, str(self.engine_path),
                          scoped_in_payload=True, fallback_terms=False)
        reader = LanguageEngine("", str(self.root), str(self.engine_path))
        mapping, issue = reader._map()
        self.assertEqual(issue, "")
        self.assertEqual(mapping, {self.popup_key: "新发光"})
        build_engine_dict({}, str(self.engine_path), scoped_in_payload=True, fallback_terms=False)
        self.assertEqual(reader._map(), ({}, ""))

    def test_automatic_terms_remain_scoped_and_undo_keeps_manual_lock(self):
        store = self.backend._store
        batch = store.save_auto_batch(str(self.store_path), [
            ("param", "S_Test", "S-1", "Screen", "滤色"),
            ("param", "BCC_Test", "BCC-1", "Screen", "屏幕"),
            ("enum", "S_Test", "S-2", "Screen", "幕布"),
        ], "当前合成")
        self.assertEqual(batch["count"], 3)
        self.assertNotIn("Screen", store.resolve())
        self.assertTrue(store.edit_auto_term(str(self.store_path), batch["id"],
                                            "param", "S_Test", "S-1", "Screen", "幕面"))
        self.assertEqual(store.undo_auto_batch(str(self.store_path), batch["id"]), 2)
        reloaded = DictStore.load(str(self.store_path))
        self.assertEqual(reloaded.auto_param_entries(), {"param\x1fS_Test\x1fS-1\x1fScreen": "幕面"})
        self.assertEqual(reloaded.auto_popup_entries(), {})
        self.assertEqual(reloaded.auto_history(), [])
