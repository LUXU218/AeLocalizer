"""Clear or recover the active dictionary, including scoped translations."""
from __future__ import annotations

from pathlib import Path

from PySide6.QtCore import Property, Signal, Slot

from core import enginedict
from core.dictstore import DictStore


class DictionaryToolsMixin:
    dictionaryToolsChanged = Signal()

    def _init_dictionary_tools(self, data_root):
        self._dictionaryPath = Path(data_root) / "store.json"
        self._clearBackup = self._dictionaryPath.with_name("dictionary-clear-undo.json")
        self._dictionaryClearing = False

    @Property(bool, notify=dictionaryToolsChanged)
    def dictionaryUndoAvailable(self):
        return self._store.clear_undo_available(self._clearBackup)

    @Slot(result=int)
    def dictionaryClearCount(self):
        try:
            return len(self._live_mapping().keys() | self._language_dictionary_entries().keys())
        except (ValueError, OSError) as exc:
            self.toast.emit("error", "无法读取当前词典，清空前请检查配置：" + str(exc)[:100])
            return -1

    def _replace_dictionary(self, store, *, clear_undo):
        legacy_synced = store.save(str(self._dictionaryPath), clear_undo=clear_undo)
        store.revision = self._store.revision + 1
        self._store = store
        self._liveMapCache = None
        self._dictRowsRev = None
        self._invalidate_lang_payload_cache()
        if not legacy_synced:
            self.toast.emit("warn", "当前词典已保存，旧版词典副本将在下次打开时重试同步。")

    def _remove_legacy_undo(self):
        try:
            self._clearBackup.unlink(missing_ok=True)
        except OSError:
            self.toast.emit("warn", "旧版撤销文件仍被占用，当前词典已保存。")

    def _publish_replaced_dictionary(self):
        if self._inv:
            self.refreshNames()
        self._bump_dict()
        self.autoTranslationHistoryChanged.emit()
        self.dictionaryToolsChanged.emit()
        self.stateChanged.emit()

    @Slot()
    def clearDictionary(self):
        if self._dictionaryClearing or self._busy or self._engineBusy or self.dictionaryClearCount() <= 0:
            return
        self._dictionaryClearing = True
        self.setAutoTranslateNewEffects(False)
        if self.autoTranslateNewEffects:
            self._dictionaryClearing = False
            return
        self._invalidate_auto_translation(pause=False, message="正在清空词典…")

        def finish(restored):
            self._dictionaryClearing = False
            if not restored:
                self._auto_status("AE 原文尚未确认恢复，词典已保留。")
                return
            try:
                before = self._store.snapshot()
                before["scoped_popup_overrides"] = self._read_scoped_popup()
                empty = DictStore()
                empty.include_packaged_effect_names = False
                empty.scoped_popup_overrides = {}
                self._replace_dictionary(empty, clear_undo=before)
            except (ValueError, OSError) as exc:
                message = "词典未清空：" + str(exc)[:100]
                self.toast.emit("error", message)
                self._auto_status(message)
                self.dictionaryToolsChanged.emit()
                return
            self._remove_legacy_undo()
            legacy = Path(self._scoped_popup_file())
            try:
                legacy.unlink(missing_ok=True)
            except OSError:
                self.toast.emit("warn", "旧下拉缓存仍被占用，已从当前词典停用。")
            if not enginedict.clear_engine_dict(str(legacy.parent)):
                self.toast.emit("warn", "旧引擎词典缓存仍被占用，下次启动会重新生成。")
            self._aiDraft = []
            self._aiDraftSummary = ""
            self._aiDraftStale = False
            self.aiDraftChanged.emit()
            self._publish_replaced_dictionary()
            self._auto_status("词典已清空，自动补译已关闭。")
            self.toast.emit("info", "词典已清空，可从「词典文件」撤销。")

        self._stop_engine(on_finished=finish)

    @Slot()
    def undoClearDictionary(self):
        if self._dictionaryClearing or self._busy or self._engineBusy or not self.dictionaryUndoAvailable:
            return
        self._invalidate_auto_translation(pause=False)
        try:
            before = self._store.clear_undo_snapshot(self._clearBackup)
            current = self._store.snapshot()
            for layer in ("builtin", "user", "user_locked", "locked_auto_terms"):
                before[layer] = (before.get(layer) or {}) | current[layer]
            for name in ("packs", "auto_batches"):
                before[name] = list({item["id"]: item for item in (before.get(name) or []) + current[name]}.values())
            before["scoped_popup_overrides"] = (before.get("scoped_popup_overrides") or {}) | self._read_scoped_popup()
            self._replace_dictionary(DictStore.from_snapshot(before), clear_undo=None)
        except (ValueError, KeyError, TypeError, OSError) as exc:
            self.toast.emit("error", "恢复词典失败：" + str(exc)[:100])
            return
        self._remove_legacy_undo()
        self._publish_replaced_dictionary()
        if self.engineRunning:
            self._hot_reload_notify()
        self.toast.emit("info", "已恢复词典。")
