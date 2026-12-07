"""词典编辑、词典包导入导出和清空撤销。"""
from __future__ import annotations

import os
import re
import time
from pathlib import Path

from PySide6.QtCore import QObject, Property, Signal, Slot

from app.dictmodel import DictListModel
from core import enginedict
from core.dictpack import PackError
from core.dictstore import DictStore
from core.encoder import describe


# 已卸载或未勾选的插件可能不在效果名清单中。
_EFFECT_PREFIX = re.compile(
    r"^(BCC |BCC\+|S_[A-Z0-9]|Trapcode |Magic Bullet |Universe |Particular|"
    r"Optical Flares|Element 3D|Plexus|Starglow|Colorista|Continuum |"
    r"GenArts |Boris FX |Rowbyte |Red Giant )")


class DictionaryToolsMixin:
    dictionaryToolsChanged = Signal()
    dictChanged = Signal()

    def _init_dictionary_tools(self, data_root):
        self._dictModel = DictListModel(self)
        self._dictionaryPath = Path(data_root) / "store.json"
        self._clearBackup = self._dictionaryPath.with_name("dictionary-clear-undo.json")
        self._dictionaryClearing = False

    def _bump_dict(self):
        self.dictChanged.emit()

    @Property(QObject, constant=True)
    def dictModel(self):
        """词典全量表模型（QML ListView 用，支持关键词过滤和单行更新）。"""
        return self._dictModel

    def _effect_name_keys(self) -> set:
        """收集插件清单中的效果名，供词典页排除。

        效果名和参数名共用 DictStore，resolve() 会同时返回两类条目。
        效果名由专用编辑器管理，词典页聚焦参数和下拉项。
        """
        try:
            return {(r.en or "").strip() for r in self._nameRows if r.en}
        except Exception:
            return set()

    def _is_effect_name(self, key: str, known: set) -> bool:
        """这个词典键是不是效果名（而不是参数名 / 下拉值）。"""
        k = (key or "").strip()
        if not k:
            return False
        if k in known:
            return True
        # 下拉值常带 "A|B|C"，前缀规则对它们没有意义
        if "|" in k:
            return False
        return bool(_EFFECT_PREFIX.match(k))


    @Slot(result=str)
    def refreshDict(self):
        """按词典版本复用已生成的参数和下拉选项行。"""
        try:
            rev = self._store.revision
            if getattr(self, "_dictRowsRev", None) != rev:
                world = self._pipl_world()
                names = self._effect_name_keys()
                rows = [
                    {"en": k, "zh": r.zh, "layer": r.layer,
                     "gauge": describe(k, r.zh, world)}
                    for k, r in self._store.resolve().items()
                    if not self._is_effect_name(k, names)
                ]
                for key, (zh, locked) in self._store.auto_scope_entries().items():
                    effect, parameter, en = key.split("\x1f")[-3:]
                    rows.append({
                        "en": en, "zh": zh, "layer": "auto_locked" if locked else "auto",
                        "scopeKey": key, "scopeLabel": f"{effect} / {parameter}",
                        "gauge": "按效果和参数应用",
                    })
                self._dictTotal = self._dictModel.setRows(rows)
                self._dictRowsRev = rev
            return "共 %d 条参数/下拉译名（效果名在「效果名」子页改）" % int(
                getattr(self, "_dictTotal", 0))
        except Exception as exc:
            return "载入词典失败：%s" % str(exc)[:80]

    def release_workspace_dictionary(self) -> None:
        """Discard rebuildable dictionary data after the workspace closes."""
        self._dictModel.clear()
        self._dictRowsRev = None
        self._store.clear_resolution_cache()

    @Slot(str)
    def filterDict(self, keyword: str):
        """按原文、译文或专属译名的效果与参数过滤。"""
        self._dictModel.setFilter(keyword or "")

    @Slot(str, str, result=str)
    def saveScopedDictEntry(self, key: str, zh: str):
        """按效果、参数和原文定位并锁定专属译名。"""
        if getattr(self, "_dictionaryClearing", False):
            return "正在清空词典，请稍后保存"
        zh = zh.strip()
        if not zh:
            return "请填写中文译名"
        revision = self._store.revision
        try:
            if not self._store.edit_auto_scope(self._store_path, key, zh):
                return "无法保存该词条，请核对译名后重试"
            if (getattr(self, "_dictRowsRev", None) == revision
                    and self._dictModel.updateScopedEntry(key, zh, "auto_locked")):
                self._dictRowsRev = self._store.revision
            self._auto_publish()
            return "已保存并锁定译名"
        except (OSError, ValueError) as exc:
            return "保存失败：%s" % str(exc)[:80]

    @Slot(str, str, result=str)
    def saveDictEntry(self, en: str, zh: str):
        """锁定手填译名，或在译名清空后恢复较低优先级的词条。"""
        en = (en or "").strip()
        zh = (zh or "").strip()
        if not en:
            return "缺少英文原名"
        try:
            if zh:
                self._store.upsert_user(en, zh, locked=True)
            else:
                self._store.remove_user(en)
            self._store.save(self._store_path)
            self._hot_reload_notify()
            r = self._store.resolve().get(en)
            if r is None:
                self._dictModel.removeEntry(en)
            else:
                self._dictModel.updateEntry(
                    en, r.zh, r.layer, describe(en, r.zh, self._pipl_world()))
            self._bump_dict()
            return "已保存：%s → %s" % (en, zh or "（恢复词典原值）")
        except Exception as exc:
            return "保存失败：%s" % str(exc)[:80]

    @Slot(str, str, result=str)
    def addDictEntry(self, en: str, zh: str):
        """新增一条词条（英文原名必须没打过空，译文也不能为空）。"""
        en = (en or "").strip()
        zh = (zh or "").strip()
        if not en:
            return "请填写英文原名"
        if not zh:
            return "请填写中文译名"
        return self.saveDictEntry(en, zh)

    @Slot(str, result=str)
    def describeEntry(self, key: str):
        r = self._store.lookup(key)
        if not r:
            return "未命中"
        world = self._pipl_world()
        return describe(key, r.zh, world)

    @Slot(str)
    def importPack(self, path: str):
        if not path or not os.path.exists(path):
            self.toast.emit("warn", "请先选择一个 .aeloc 词典包")
            return
        try:
            with open(path, "rb") as f:
                data = f.read()
            pv = self._store.preview_import(data)
            if not pv.verify_ok:
                raise PackError(pv.verify_msg)
            info = self._store.import_pack(data)
            self._store.save(self._store_path)
            self._hot_reload_notify()
            self.stateChanged.emit()
            self._bump_dict()
            self.toast.emit(
                "info", "已导入 %s v%s（%d 条，%s）· %s"
                % (info.name, info.version, info.entries, info.verify_msg, pv.summary)
            )
        except Exception as exc:
            self.toast.emit("error", "导入失败：%s" % exc)

    @Slot(str, result=str)
    def exportDict(self, path: str):
        """把当前全部生效词条导出为可重新导入的 .aeloc 词典包。"""
        path = (path or "").strip().replace("file:///", "")
        if not path:
            return "未指定导出路径"
        if not path.lower().endswith(".aeloc"):
            path += ".aeloc"
        try:
            from core.dictpack.pack import build_pack, write_pack

            entries = {}
            for k, r in self._store.resolve().items():
                if r.zh:
                    entries[k] = {"zh": r.zh, "priority": 50,
                                  "note": "来源:%s" % r.layer}
            if not entries:
                return "词典为空，没有可导出的内容"
            data = build_pack(
                pack_id="com.aelocalizer.user-backup",
                name="AeLocalizer 词典备份",
                version=time.strftime("%Y.%m.%d"),
                author="AeLocalizer",
                entries=entries,
                applies_to={
                    "aeVersions": ["2021", "2022", "2023", "2024", "2025", "2026"],
                    "plugins": [],
                    "encoding": "auto",
                },
                description="当前生效词条的完整备份（%d 条）" % len(entries),
            )
            write_pack(data, path)
            msg = "已导出 %d 条到 %s" % (len(entries), path)
            self.toast.emit("info", msg)
            return msg
        except Exception as exc:
            msg = "导出失败：%s" % str(exc)[:100]
            self.toast.emit("error", msg)
            return msg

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
