"""Coordinate AE missing-term detection, translation and saved batch history."""
from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
import threading
import time
import weakref

from PySide6.QtCore import Property, Qt, Signal, Slot

from core import auto_translation as capture, engine, proc, settings
from core.inventory import CH_ENUM, CH_PARAM
from core.legacy.reader import LegacyDictError

_AUTO_ENABLED = "translate_new_effects"
_AUTO_SCOPE_WAIT = "请在「插件翻译」中勾选要补译的插件，并开启参数名与下拉值通道。"


@dataclass
class _Run:
    mode: str
    epoch: int
    cancel: threading.Event = field(default_factory=threading.Event)
    addition_received: threading.Event = field(default_factory=threading.Event)
    translator: object = None


def _send(owner, signal, value):
    backend = owner()
    if backend is not None:
        try:
            getattr(backend, signal).emit(value)
        except RuntimeError:
            pass  # Qt may already have destroyed the application object.


class AutoTranslationMixin:
    autoTranslationChanged = Signal()
    autoTranslationHistoryChanged = Signal()
    _autoTranslationProgress = Signal(object)
    _autoTranslationResult = Signal(object)

    def _init_auto_translation(self, data_root):
        self._autoRoot = Path(data_root)
        self._autoEnabled = settings.get(data_root, _AUTO_ENABLED, False) is True
        self._autoEpoch = 0
        self._autoRun = None
        self._autoCallbacks = None
        self._autoHost = None
        self._autoSnapshot = None
        self._autoAttempted = set()
        self._autoAdditionIDs = {}
        self._autoAdditionTerms = {}
        self._autoFallbackAttempted = set()
        self._autoCompositionQueued = False
        self._autoPollAt = 0.0
        self._autoPending = []
        self._autoPendingReasons = {}
        self._autoMessage = "等待 AE 就绪，开始识别新增效果。" if self._autoEnabled else ""
        self._autoTranslationProgress.connect(self._auto_progress, Qt.ConnectionType.QueuedConnection)
        self._autoTranslationResult.connect(self._auto_deliver, Qt.ConnectionType.QueuedConnection)

    @Property(bool, notify=autoTranslationChanged)
    def autoTranslateNewEffects(self):
        return self._autoEnabled

    @Property(bool, notify=autoTranslationChanged)
    def autoTranslationRunning(self):
        return (self._autoCompositionQueued
                or (self._autoRun is not None and self._autoRun.mode != "probe"))

    @Property(str, notify=autoTranslationChanged)
    def autoTranslationStatus(self):
        return self._autoMessage

    @Property("QVariantList", notify=autoTranslationChanged)
    def autoTranslationPending(self):
        return [dict(vars(row), reason=self._autoPendingReasons.get(row, "")) for row in self._autoPending]

    @Property("QVariantList", notify=autoTranslationHistoryChanged)
    def autoTranslationHistory(self):
        return self._store.auto_history()

    def _auto_status(self, message, pending=None, reasons=None):
        if pending is not None:
            self._autoPending = pending
            self._autoPendingReasons = reasons or {}
        if self._autoMessage != message or pending is not None:
            self._autoMessage = message
            self.autoTranslationChanged.emit()

    @Slot(bool)
    def setAutoTranslateNewEffects(self, enabled):
        if enabled and getattr(self, "_dictionaryClearing", False):
            self.autoTranslationChanged.emit()
            return
        if enabled == self._autoEnabled:
            return
        if not settings.put(str(self._autoRoot), _AUTO_ENABLED, enabled):
            self.toast.emit("error", "无法保存自动补译设置")
            self.autoTranslationChanged.emit()
            return
        self._autoEnabled = enabled
        manual_running = self._autoRun is not None and self._autoRun.mode == "composition"
        if not enabled and not manual_running:
            self._invalidate_auto_translation(pause=False)
        if manual_running:
            self.autoTranslationChanged.emit()
        else:
            message = "自动补译已关闭。"
            if enabled:
                message = "等待 AE 就绪，开始识别新增效果。" if any(self._auto_scopes()) else _AUTO_SCOPE_WAIT
            self._auto_status(message, [])
        if enabled:
            self._enable_auto_translation_engine()

    def _invalidate_auto_translation(self, *, pause=True, message=None):
        """Cancel pending reads and translations and discard their queued results."""
        self._autoEpoch += 1
        run = self._autoRun
        if run is not None:
            run.cancel.set()
            if run.translator is not None:
                run.translator.cancel()
            self._autoRun = None
            self._autoCallbacks = None
        self._autoHost = None
        self._autoSnapshot = None
        self._autoAttempted.clear()
        self._autoAdditionIDs.clear()
        self._autoAdditionTerms.clear()
        self._autoFallbackAttempted.clear()
        self._autoCompositionQueued = False
        self._autoPollAt = 0.0
        if pause and self._autoEnabled:
            self._autoEnabled = False
            settings.put(str(self._autoRoot), _AUTO_ENABLED, False)
        self._auto_status(message if message is not None else
                          ("自动补译已暂停。" if pause else ""), [])
        if pause:
            self.autoTranslationHistoryChanged.emit()

    def _auto_capture_path(self):
        guard, _ = engine.find_guard()
        return Path(guard).parent / "out" / "label_diagnostics.json" if guard else None

    def auto_addition_epoch(self):
        if (self._autoEnabled and not getattr(self, "_dictionaryClearing", False)
                and not getattr(self, "_effectWritesSuspended", False)):
            return self._autoEpoch

    def _auto_scopes(self):
        return tuple(self._effect_scope(channel, selected_only=True) for channel in (CH_PARAM, CH_ENUM))

    def _auto_term_in_scope(self, term):
        channel = CH_ENUM if term.kind == "enum" else CH_PARAM
        return self._effect_in_scope(term.effect, channel, selected_only=True)

    def queue_auto_addition(self, epoch, host, request_id, terms):
        """Accept exact readback from the already verified Quick Search application."""
        if (epoch is None or epoch != self.auto_addition_epoch() or host is None
                or not isinstance(request_id, str) or not request_id or request_id in self._autoAdditionIDs
                or self._autoHost not in (None, host)):
            return
        terms = [term for term in terms if self._auto_term_in_scope(term)]
        if not terms:
            return
        self._autoHost = host
        self._autoAdditionIDs[request_id] = None
        if len(self._autoAdditionIDs) > 128:
            self._autoAdditionIDs.pop(next(iter(self._autoAdditionIDs)))
        for term in terms:
            self._autoAdditionTerms.setdefault(term.automatic_key, term)
        if self._autoRun is not None:
            self._autoRun.addition_received.set()
        self._autoPollAt = 0.0

    def _start_auto_additions(self, host, path, rows=(), menus=None):
        if self._autoAdditionTerms:
            # Prefer AE's just-read label for the same parameter identity.
            confirmed = dict(self._autoAdditionTerms)
            for row in rows:
                confirmed.setdefault(row.automatic_key, row)
            snapshot = capture.menu_snapshot(path, host) if path else {}
            rows, menus = capture.terms_with_options(confirmed.values(), snapshot)
            self._autoAdditionTerms.clear()
        if rows:
            self._auto_start(host, rows, "新增效果", menus=menus)

    def _auto_job(self, mode):
        run = _Run(mode, self._autoEpoch)
        self._autoRun = run
        if mode != "probe":
            self.autoTranslationChanged.emit()
        return run

    def _auto_finish(self, run):
        if self._autoRun is run:
            self._autoRun = None
            if run.mode != "probe":
                self.autoTranslationChanged.emit()
        return run.epoch == self._autoEpoch and not run.cancel.is_set()

    def _run_auto(self, work, done, *, run, fail):
        if run.cancel.is_set():
            return
        self._autoCallbacks = (run, done, fail)
        owner = weakref.ref(self)

        def worker():
            try:
                result, error = work(), None
            except Exception as exc:
                result, error = None, str(exc)
            if not run.cancel.is_set():
                _send(owner, "_autoTranslationResult", (run, result, error))

        thread = threading.Thread(target=worker, name="aeloc-auto-translate", daemon=True)
        try:
            thread.start()
        except RuntimeError:
            self._autoCallbacks = None
            fail("暂时无法启动补译任务。")

    @Slot(object)
    def _auto_deliver(self, outcome):
        run, result, error = outcome
        callbacks = self._autoCallbacks
        if callbacks is None or callbacks[0] is not run or run.cancel.is_set():
            return
        self._autoCallbacks = None
        if error is None:
            callbacks[1](result)
        else:
            callbacks[2](error)

    def _auto_words(self):
        from app.backend import _collect_merged_layers

        engine_words = _collect_merged_layers(str(self._autoRoot / "engine_dict"))
        # Engine tables can retain scoped keys from older payloads. Only the
        # current store and manual editor own exact candidate decisions.
        words = {en: rec["zh"] for en, rec in engine_words.items()
                 if "\x1f" not in en and rec.get("zh")}
        current = self._store.resolve()
        words.update({en: rec.zh for en, rec in current.items()
                      if "\x1f" not in en and rec.zh and rec.layer != "auto"})
        words.update(self._store.auto_param_entries())
        words.update(self._store.auto_popup_entries())
        words.update(self._read_scoped_popup())
        return words

    def _auto_missing(self, rows, words=None):
        from app.backend import _is_junk_enum

        if words is None:
            words = self._auto_words()
        for row in rows:
            if not self._auto_term_in_scope(row) or not capture.good_label(row.en):
                continue
            exact = row.scope_key if row.kind == "enum" else "param\x1f" + row.scope_key
            if exact in words or (row.kind == "enum" and _is_junk_enum(row.en)):
                continue
            normalized = " ".join(row.en.split())
            if row.en in words or normalized in words:
                continue
            yield row

    def _auto_fail(self, run, detail):
        if self._auto_finish(run):
            self._auto_status(detail)

    @Slot()
    def translateCurrentComposition(self):
        if getattr(self, "_dictionaryClearing", False):
            self.toast.emit("info", "正在清空词典，请稍后再补译。")
            return
        if self._autoRun is not None and self._autoRun.mode == "probe" and not self._autoRun.cancel.is_set():
            self._autoCompositionQueued = True
            self._auto_status("正在结束后台扫描，随后读取当前合成…", [])
            return
        if self._autoRun is not None or self._busy or self._engineBusy:
            self.toast.emit("warn", "补译任务正在处理，稍后再试。")
            return
        run = self._auto_job("composition")
        self._auto_status("正在读取当前合成中的效果和参数…", [])
        path = self._auto_capture_path()
        root = self._autoRoot

        def work():
            return capture.current_composition_terms(root, path, cancelled=run.cancel.is_set)

        def done(res):
            if self._auto_finish(run):
                host, rows, menus = res
                self._auto_start(host, rows, "当前合成", menus=menus)

        self._run_auto(work, done, run=run,
                       fail=lambda msg: self._auto_fail(run, (msg.splitlines() or ["无法读取当前合成"])[0][:220]))

    def _poll_auto_translation(self, hosts):
        if not self._autoEnabled or getattr(self, "_dictionaryClearing", False):
            return
        if self._autoRun is not None and self._autoRun.mode == "composition":
            return
        if getattr(self, "_effectWritesSuspended", False):
            self._auto_status("汉化引擎已停止，请启动引擎继续自动补译。")
            return
        scopes = self._auto_scopes()
        if not any(scopes):
            self._auto_status(_AUTO_SCOPE_WAIT)
            return
        now = time.monotonic()
        host = capture.host_key(hosts[0]) if len(hosts) == 1 else None
        if host is None:
            # The AE script relay can briefly add a process to the host list.
            # Delay reads while it settles without losing the earlier baseline.
            self._auto_status("等待一个可确认的 AE 编辑会话。")
            return
        if self._autoHost != host:
            self._invalidate_auto_translation(pause=False)
            self._autoHost = host
        if self._autoRun is not None or self._busy or self._engineBusy or now < self._autoPollAt:
            return
        self._autoPollAt = now + 3.0
        running = self.engineRunning
        if not running:
            status = engine.control_status()
            running = (status.get("mode") == "on" and capture.host_key(status.get("host")) == host
                       and engine.profile_runtime_confirmed(status))
        if not running:
            self._auto_status("等待汉化引擎启动。")
            self._auto_restore_engine_async()
            return
        path = self._auto_capture_path()
        if self._autoAdditionTerms:
            self._start_auto_additions(host, path)
            return
        run = self._auto_job("probe")
        previous = self._autoSnapshot
        root, editor = self._autoRoot, hosts[0]
        handled = {key[1] for key in self._autoAttempted if key[0] == "param"}
        attempted = self._autoFallbackAttempted.copy()
        configured = not self._ai_config().validate()

        def work():
            snapshot, rows, menus = capture.new_effect_terms(editor, root, path, previous,
                                                             cancelled=run.cancel.is_set)
            missing = {(address, effect) for address, effect in snapshot.unreadable
                       if effect not in handled and (address, effect) not in attempted
                       and any(effect in scope for scope in scopes)}
            if not missing or not configured or run.cancel.is_set() or run.addition_received.is_set():
                return snapshot, rows, menus, set(), ""
            if not capture.foreground_editor(host[0]):
                return snapshot, rows, menus, set(), "已确认有新增效果。返回 AE 前台后可读取其参数。"
            effects = {effect for _, effect in missing}
            try:
                _, found, evidence = capture.current_composition_terms(
                    root, path, cancelled=run.cancel.is_set, only_host=host, only_effects=effects)
            except (OSError, RuntimeError):
                found, evidence = [], capture.MenuEvidence()
            combined_menus = capture.MenuEvidence(
                tuple(set(menus.definitions + evidence.definitions)),
                max(menus.unowned, evidence.unowned), max(menus.unconfirmed, evidence.unconfirmed))
            note = "" if found else "已确认新增效果，当前合成未读到可补译的参数。"
            return snapshot, rows + found, combined_menus, missing, note

        def done(result):
            if not self._auto_finish(run):
                return
            snapshot, rows, menus, fallback_attempted, note = result
            self._autoFallbackAttempted.update(fallback_attempted)
            if self._start_queued_composition():
                return
            self._autoSnapshot = snapshot if snapshot.roots else None
            if not snapshot.roots:
                self._auto_status("还没有确认可跟踪的效果图层。可展开 AE 效果控件后再试，或一键补译当前合成。")
            elif previous is None:
                self._auto_status("自动补译正在跟踪已识别图层。打开新工程或新建图层后，可一键补译当前合成。")
            elif self._autoSnapshot.signature != previous.signature:
                self._autoAttempted.clear()
                self._auto_status("AE 读取布局有变化，已重新识别现有效果。", [])
            if rows or self._autoAdditionTerms:
                self._start_auto_additions(host, path, rows, menus)
            elif note:
                self._auto_status(note)

        def fail(msg):
            if self._auto_finish(run):
                self._autoPollAt = time.monotonic() + 15.0
                if not self._start_queued_composition():
                    if self._autoAdditionTerms:
                        self._start_auto_additions(host, path)
                    else:
                        self._auto_status("暂时无法读取新增效果：" + (msg.splitlines() or ["未知错误"])[0][:120])

        self._run_auto(work, done, run=run, fail=fail)

    def _start_queued_composition(self):
        if not self._autoCompositionQueued:
            return False
        self._autoCompositionQueued = False
        self.autoTranslationChanged.emit()
        self.translateCurrentComposition()
        return True

    def _auto_start(self, host, rows, origin, *, menus=None):
        menus = menus or capture.MenuEvidence()
        menu_note = menus.note()
        if menu_note:
            menu_note = " " + menu_note
        automatic = origin == "新增效果"
        if automatic:
            candidates = {}
            for row in rows:
                if row.automatic_key not in self._autoAttempted:
                    candidates.setdefault(row.automatic_key, row)
            rows = list(candidates.values())
            if not rows:
                return
        try:
            rows = list(self._auto_missing(rows))
        except (LegacyDictError, OSError, ValueError):
            self._auto_status("无法核对已保存的词典或下拉译名。")
            return
        if not rows:
            if not automatic:
                self._auto_status("当前合成在已选插件范围内没有可补译的缺词。" + menu_note, [])
            elif menu_note and not self._autoPending:
                self._auto_status(menu_note.strip())
            return
        config = self._ai_config()
        problems = config.validate()
        if problems:
            self._auto_status("请在「翻译」页完成服务配置：" + problems[0], rows)
            return
        if automatic:
            self._autoAttempted.update(row.automatic_key for row in rows)
        glossary = self._terms_for_ai()
        run = self._auto_job("automatic" if automatic else "composition")
        self._auto_status("正在补译 0 / %d 条…" % len(rows), rows)
        owner = weakref.ref(self)

        def work():
            accepted, issue = capture.translate_terms(
                config, glossary, rows, run.cancel,
                lambda done, total: _send(owner, "_autoTranslationProgress", (run, done, total)),
                lambda translator: setattr(run, "translator", translator))
            if run.cancel.is_set():
                return [], ""
            for _ in range(3):
                hosts = proc.list_ae_hosts()
                if len(hosts) == 1 and capture.host_key(hosts[0]) == host:
                    return accepted, issue
                if hosts and host not in {capture.host_key(row) for row in hosts}:
                    break
                if run.cancel.wait(0.2):
                    break
            if not run.cancel.is_set():
                raise RuntimeError("AE 会话已变化，本次结果已取消。")
            return [], ""

        def done(result):
            if not self._auto_finish(run):
                return
            accepted, issue = result
            try:
                words = self._auto_words()
                eligible = set(self._auto_missing((row for row, _ in accepted), words))
                unfit = menus.reject_unfit([(row, zh) for row, zh in accepted if row in eligible], words)
                eligible.difference_update(unfit)
                batch = [(row.kind, row.effect, row.parameter, row.en, zh)
                         for row, zh in accepted if row in eligible]
                saved = self._store.save_auto_batch(
                    str(self._autoRoot / "store.json"), batch, origin) if batch else None
                incomplete = list(self._auto_missing(rows))
            except (LegacyDictError, OSError, ValueError) as exc:
                self._auto_status("保存补译失败：" + str(exc)[:120], rows)
                return
            if saved:
                self._auto_publish()
            message = "已保存 %d 条。" % saved["count"] if saved else "本次没有保存新译名。"
            if incomplete:
                message += " 待处理 %d 条。" % len(incomplete)
            reasons = {row: "译名写入后会超过已验证的下拉容量" for row in unfit}
            self._auto_status(message + ((" " + issue) if issue else "") + menu_note, incomplete, reasons)

        self._run_auto(work, done, run=run,
                       fail=lambda msg: self._auto_fail(run, (msg.splitlines() or ["补译未完成"])[0][:220]))

    @Slot(object)
    def _auto_progress(self, state):
        run, done, total = state
        if self._autoRun is run and run.epoch == self._autoEpoch:
            self._auto_status("正在补译 %d / %d 条…" % (done, total))

    def _auto_publish(self):
        self._hot_reload_notify()
        self.refreshDict()
        self._bump_dict()
        self.autoTranslationHistoryChanged.emit()

    @Slot(str, str, str, str, str, str, result=bool)
    def lockAutoTranslation(self, batch_id, kind, effect, parameter, en, zh):
        if getattr(self, "_dictionaryClearing", False):
            return False
        zh = zh.strip()
        if not zh or len(zh) > 120 or any(ch in zh for ch in "|\x1f\x00\n\r"):
            self.toast.emit("warn", "请输入 1–120 字的译名，译名不能包含竖线或换行。")
            return False
        try:
            saved = self._store.edit_auto_term(
                str(self._autoRoot / "store.json"), batch_id, kind, effect, parameter, en, zh)
        except (OSError, ValueError):
            self.toast.emit("error", "修改并锁定失败，请重新选择词条。")
            return False
        if saved:
            self._auto_publish()
            self.toast.emit("info", "已锁定此译名。")
        return bool(saved)

    @Slot(str)
    def undoAutoTranslation(self, batch_id):
        if getattr(self, "_dictionaryClearing", False):
            return
        self._invalidate_auto_translation(pause=False)
        try:
            revision = self._store.revision
            count = self._store.undo_auto_batch(str(self._autoRoot / "store.json"), batch_id)
        except (OSError, ValueError) as exc:
            self._auto_status("撤销失败：" + str(exc)[:120])
            return
        if self._store.revision != revision:
            self._auto_publish()
            self._auto_status("已撤销 %d 条补译。" % count if count else "已撤销此批，锁定译名已保留。")
        else:
            self._auto_status("这批补译已不在记录中。")
