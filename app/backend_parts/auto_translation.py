"""Coordinate AE missing-term detection, translation and saved batch history."""
from __future__ import annotations

from dataclasses import dataclass, field
from hashlib import sha256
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
_WATCH_STATUS = {
    "connecting": "等待 AE 前台，开始监听新增效果。",
    "waiting": "等待 AE 打开可读取的合成。",
    "reading": "正在识别当前合成中的效果…",
    "watching": "正在监听当前合成中新增的效果。",
}


@dataclass
class _Run:
    mode: str
    epoch: int
    cancel: threading.Event = field(default_factory=threading.Event)
    translator: object = None


def _send(owner, signal, value):
    backend = owner()
    if backend is not None:
        try:
            getattr(backend, signal).emit(value)
        except RuntimeError:
            pass  # Qt may already have destroyed the application object.


def _verify_auto_host(host, cancelled):
    for _ in range(3):
        hosts = [capture.host_key(row) for row in proc.list_ae_hosts()]
        if hosts == [host]:
            return
        if (hosts and host not in hosts) or cancelled.wait(0.2):
            break
    raise RuntimeError("AE 会话已变化，本次补译已取消。")


def _auto_request_keys(config):
    account = (config.endpoint(), sha256(config.api_key.encode("utf-8")).digest())
    return account, (*account, config.resolved().model)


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
        self._autoWatch = None
        self._autoWatchScopes = None
        self._autoWatchState = None
        self._autoAttempted = set()
        self._autoAdditionIDs = {}
        self._autoAdditionTerms = {}
        self._autoQueued = None
        self._autoPollAt = 0.0
        self._autoPending = []
        self._autoPendingReasons = {}
        self._autoPendingHost = None
        self._autoPendingMenus = capture.MenuEvidence()
        self._autoAccountBlocks = {}
        self._autoMessage = "等待 AE 就绪，开始识别当前合成中的效果。" if self._autoEnabled else ""
        self._autoTranslationProgress.connect(self._auto_progress, Qt.ConnectionType.QueuedConnection)
        self._autoTranslationResult.connect(self._auto_deliver, Qt.ConnectionType.QueuedConnection)

    @Property(bool, notify=autoTranslationChanged)
    def autoTranslateNewEffects(self):
        return self._autoEnabled

    @Property(bool, notify=autoTranslationChanged)
    def autoTranslationRunning(self):
        return (self._autoQueued is not None
                or (self._autoRun is not None and self._autoRun.mode != "probe"))

    @Property(bool, notify=autoTranslationChanged)
    def autoTranslationCanRetry(self):
        return bool(self._autoPending and self._autoPendingHost and not self.autoTranslationRunning
                    and not getattr(self, "_dictionaryClearing", False))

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
            owners = {(row.effect, row.parameter) for row in pending if row.kind == "enum"}
            self._autoPendingMenus = capture.MenuEvidence(tuple(
                menu for menu in self._autoPendingMenus.definitions if (menu.effect, menu.parameter) in owners))
            if not pending:
                self._autoPendingHost = None
        if self._autoMessage != message or pending is not None:
            self._autoMessage = message
            self.autoTranslationChanged.emit()

    def _merge_auto_pending(self, host, rows, menus):
        if self._autoPendingHost != host:
            self._autoPending = []
            self._autoPendingReasons = {}
            self._autoPendingMenus = capture.MenuEvidence()
        self._autoPendingHost = host
        pending = list(dict.fromkeys([*self._autoPending, *rows]))
        definitions = tuple(dict.fromkeys(self._autoPendingMenus.definitions + menus.definitions))
        self._autoPendingMenus = capture.MenuEvidence(definitions)
        return pending

    def _auto_service_outcome(self, config, blocking_status, message, *, explicit):
        account, model = _auto_request_keys(config)
        if blocking_status:
            key = model if blocking_status == 404 else account
            self._autoAccountBlocks[key] = message
        elif explicit:
            cleared = tuple(reason for key in (account, model)
                            if (reason := self._autoAccountBlocks.pop(key, None)))
            if cleared:
                self._auto_refresh_recovered_status(account, cleared)

    def _auto_refresh_recovered_status(self, recovered_account, cleared):
        account, model = _auto_request_keys(self._ai_config())
        if account != recovered_account:
            return
        blocked = self._autoAccountBlocks.get(account) or self._autoAccountBlocks.get(model)
        expired = tuple(reason for reason in cleared if reason != blocked)
        reasons = {row: reason for row, reason in self._autoPendingReasons.items()
                   if not reason.endswith(expired)}
        message = self._autoMessage
        if self._autoEnabled and any(reason in message for reason in expired):
            if blocked:
                message = "自动补译已暂停。" + blocked
            elif self._autoPending:
                message = "翻译服务已恢复。待处理 %d 条。" % len(self._autoPending)
            else:
                message = "翻译服务已恢复。"
        if reasons != self._autoPendingReasons or message != self._autoMessage:
            self._auto_status(message, self._autoPending, reasons)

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
        if not enabled:
            if manual_running:
                self._close_auto_watch()
            else:
                self._invalidate_auto_translation(pause=False, keep_pending=True)
        if manual_running:
            self.autoTranslationChanged.emit()
        else:
            message = "自动补译已关闭。"
            if enabled:
                message = "等待 AE 就绪，开始识别当前合成中的效果。" if any(self._auto_scopes()) else _AUTO_SCOPE_WAIT
                if self._autoPending:
                    account, model = _auto_request_keys(self._ai_config())
                    blocked = self._autoAccountBlocks.get(account) or self._autoAccountBlocks.get(model)
                    message = ("自动补译已暂停。" + blocked if blocked
                               else "待处理 %d 条。" % len(self._autoPending))
            self._auto_status(message)
        if enabled:
            self._enable_auto_translation_engine()

    def _invalidate_auto_translation(self, *, pause=True, message=None, keep_pending=False):
        """Cancel pending reads and translations and discard their queued results."""
        self._autoEpoch += 1
        run = self._autoRun
        if run is not None:
            run.cancel.set()
            if run.translator is not None:
                run.translator.cancel()
            self._autoRun = None
            self._autoCallbacks = None
        self._close_auto_watch()
        self._autoHost = None
        self._autoAttempted.clear()
        if keep_pending:
            self._autoAttempted.update(row.automatic_key for row in self._autoPending)
        self._autoAdditionIDs.clear()
        self._autoAdditionTerms.clear()
        self._autoQueued = None
        self._autoPollAt = 0.0
        if pause and self._autoEnabled:
            self._autoEnabled = False
            settings.put(str(self._autoRoot), _AUTO_ENABLED, False)
        if message is None:
            message = self._autoMessage if keep_pending else ("自动补译已暂停。" if pause else "")
        self._auto_status(message, None if keep_pending else [])
        if pause:
            self.autoTranslationHistoryChanged.emit()

    def _close_auto_watch(self):
        watch = self._autoWatch
        if watch is None:
            return
        run = self._autoRun
        if run is not None and run.mode == "probe":
            run.cancel.set()
            self._autoRun = None
            self._autoCallbacks = None
        self._autoWatch = None
        self._autoWatchScopes = None
        self._autoWatchState = None
        self._autoPollAt = 0.0
        try:
            watch.close()
        except OSError:
            pass  # An unrenewed lease also expires in AE.

    def _auto_watch_retry(self, detail):
        self._autoPollAt = time.monotonic() + 4.0
        self._autoWatchState = None
        if not self._autoPending:
            message = (detail.splitlines() or ["读取未完成"])[0][:120]
            self._auto_status("暂时无法监听新增效果：" + message)

    def _renew_auto_watch(self):
        if self._autoWatch is None:
            return True
        try:
            self._autoWatch.renew()
        except (OSError, RuntimeError) as exc:
            self._close_auto_watch()
            self._auto_watch_retry(str(exc))
            return False
        return True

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
        self._autoPollAt = 0.0

    def _start_auto_additions(self, host, path, rows=(), menus=None):
        if self._autoAdditionTerms:
            # Prefer AE's just-read label for the same parameter identity.
            confirmed = dict(self._autoAdditionTerms)
            for row in rows:
                confirmed.setdefault(row.automatic_key, row)
            snapshot = capture.menu_snapshot(path, host) if path else {}
            rows, current = capture.terms_with_options(confirmed.values(), snapshot)
            menus = menus or capture.MenuEvidence()
            menus = capture.MenuEvidence(
                tuple(dict.fromkeys(menus.definitions + current.definitions)),
                max(menus.unowned, current.unowned), max(menus.unconfirmed, current.unconfirmed),
                max(menus.known_not_queued, current.known_not_queued))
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
            if not self._auto_term_in_scope(row) or not capture.good_term(row):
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
            self._autoQueued = "composition"
            self._auto_status("正在结束后台扫描，随后读取当前合成…")
            return
        if self._autoRun is not None or self._busy or self._engineBusy:
            self.toast.emit("warn", "补译任务正在处理，稍后再试。")
            return
        run = self._auto_job("composition")
        self._auto_status("正在读取当前合成中的效果和参数…")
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

    @Slot()
    def retryAutoTranslation(self):
        if not self.autoTranslationCanRetry:
            return
        if self._busy or self._engineBusy:
            self.toast.emit("warn", "有任务正在进行，请稍后重试待处理词条。")
            return
        if self._autoRun is not None:
            self._autoQueued = "retry"
            self._auto_status("正在结束后台扫描，随后重试待处理词条…")
            return
        self._auto_start(self._autoPendingHost, self._autoPending, "重试待处理", menus=self._autoPendingMenus)

    def _poll_auto_translation(self, hosts):
        if not self._autoEnabled or getattr(self, "_dictionaryClearing", False):
            self._close_auto_watch()
            return
        manual = self._autoRun is not None and self._autoRun.mode == "composition"
        if getattr(self, "_effectWritesSuspended", False):
            self._close_auto_watch()
            if not manual and not self._start_queued_auto():
                self._auto_status("汉化引擎已停止，请启动引擎继续自动补译。")
            return
        scopes = self._auto_scopes()
        if not any(scopes):
            self._close_auto_watch()
            if not manual and not self._start_queued_auto():
                self._auto_status(_AUTO_SCOPE_WAIT)
            return
        if self._autoWatch is not None and self._autoWatchScopes != scopes:
            self._close_auto_watch()
        now = time.monotonic()
        host = capture.host_key(hosts[0]) if len(hosts) == 1 else None
        if host is None:
            # Initial script delivery can briefly expose both the target editor and the relay.
            if (self._autoWatch is not None and self._autoWatchState in (None, "connecting")
                    and self._autoRun is not None and self._autoRun.mode == "probe"
                    and any(capture.host_key(editor) == self._autoHost for editor in hosts)):
                return
            self._close_auto_watch()
            if not manual and not self._start_queued_auto() and not self._autoPending:
                self._auto_status("等待一个可确认的 AE 编辑会话。")
            return
        if self._autoHost != host:
            if manual:
                self._close_auto_watch()
                return
            self._invalidate_auto_translation(pause=False, keep_pending=self._autoPendingHost == host)
            self._autoHost = host
        # Keep the AE-side baseline alive while a translation or manual read is in progress.
        if not self._renew_auto_watch():
            return
        if self._autoRun is not None or self._busy or self._engineBusy:
            return
        if self._start_queued_auto() or now < self._autoPollAt:
            return
        self._autoPollAt = now + 1.0
        running = self.engineRunning
        if not running:
            status = engine.control_status()
            running = (status.get("mode") == "on" and capture.host_key(status.get("host")) == host
                       and engine.profile_runtime_confirmed(status))
        if not running:
            self._close_auto_watch()
            self._autoPollAt = now + 1.0
            self._auto_status("等待汉化引擎启动。")
            self._auto_restore_engine_async()
            return
        path = self._auto_capture_path()
        if self._autoAdditionTerms:
            self._start_auto_additions(host, path)
            return
        if self._autoWatch is None:
            try:
                self._autoWatch = capture.CompositionWatch(
                    self._autoRoot, hosts[0], effects=frozenset().union(*scopes),
                    include_existing=True)
            except (OSError, RuntimeError) as exc:
                self._auto_watch_retry(str(exc))
                return
            self._autoWatchScopes = scopes
            if not self._renew_auto_watch():
                return
        watch = self._autoWatch
        run = self._auto_job("probe")

        def work():
            return watch.sample(path, cancelled=run.cancel.is_set)

        def done(result):
            if not self._auto_finish(run):
                return
            state, rows, menus = result
            if state != self._autoWatchState:
                self._autoWatchState = state
                if not self._autoPending:
                    self._auto_status(
                        "正在监听并补译当前合成中的已有和新增效果。"
                        if state == "watching" else _WATCH_STATUS[state])
            if self._start_queued_auto() or self._busy or self._engineBusy:
                return
            if rows or self._autoAdditionTerms:
                self._start_auto_additions(host, path, rows, menus)

        def fail(msg):
            if self._auto_finish(run):
                self._close_auto_watch()
                self._auto_watch_retry(msg)
                if (not self._start_queued_auto() and not self._busy and not self._engineBusy
                        and self._autoAdditionTerms):
                    self._start_auto_additions(host, path)

        self._run_auto(work, done, run=run, fail=fail)

    def _start_queued_auto(self):
        queued = self._autoQueued
        if queued is None:
            return False
        if self._autoRun is not None or self._busy or self._engineBusy:
            # Reserve the next turn for the user's request while the current job finishes.
            return True
        self._autoQueued = None
        self.autoTranslationChanged.emit()
        if queued == "retry":
            self.retryAutoTranslation()
        else:
            self.translateCurrentComposition()
        return True

    def _auto_start(self, host, rows, origin, *, menus=None):
        if self._autoPendingHost not in (None, host):
            self._autoAttempted.clear()
            self._auto_status("", [])
        rows = list(rows)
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
            message = "无法核对已保存的词典或下拉译名。"
            relevant = [row for row in rows if self._auto_term_in_scope(row) and capture.good_term(row)]
            pending = self._merge_auto_pending(host, relevant, menus)
            reasons = {**self._autoPendingReasons, **dict.fromkeys(relevant, message)}
            self._auto_status(message, pending, reasons)
            return
        if not rows:
            if not automatic:
                if origin == "重试待处理":
                    self._auto_status("已选插件范围内没有待重试的词条。", [])
                else:
                    self._auto_status("当前合成在已选插件范围内没有可补译的缺词。" + menu_note)
            elif menu_note and not self._autoPending:
                self._auto_status(menu_note.strip())
            return
        pending = self._merge_auto_pending(host, rows, menus)
        definitions = self._autoPendingMenus
        reasons = dict(self._autoPendingReasons)
        config = self._ai_config()
        problems = config.validate()
        if problems:
            message = "请在「翻译」页完成服务配置：" + problems[0]
            reasons.update({row: message for row in rows})
            self._auto_status(message, pending, reasons)
            return
        account, model = _auto_request_keys(config)
        self._autoAttempted.update(row.automatic_key for row in rows)
        blocked = self._autoAccountBlocks.get(account) or self._autoAccountBlocks.get(model)
        if automatic and blocked:
            reasons.update({row: blocked for row in rows})
            self._auto_status("自动补译已暂停。" + blocked, pending, reasons)
            return
        glossary = self._terms_for_ai()
        run = self._auto_job("automatic" if automatic else "composition")
        self._auto_status("正在补译 0 / %d 条…" % len(rows), pending, reasons)
        owner = weakref.ref(self)

        def work():
            _verify_auto_host(host, run.cancel)
            result = capture.translate_terms(
                config, glossary, rows, run.cancel,
                lambda done, total: _send(owner, "_autoTranslationProgress", (run, done, total)),
                lambda translator: setattr(run, "translator", translator), menus=definitions)
            if not run.cancel.is_set():
                _verify_auto_host(host, run.cancel)
            return result

        def done(result):
            if not self._auto_finish(run):
                return
            self._auto_service_outcome(config, result.blocking_status, result.message,
                                       explicit=not automatic and result.service_confirmed)
            new_reasons = {**self._autoPendingReasons, **result.pending}
            try:
                words = self._auto_words()
                accepted = result.accepted
                eligible = set(self._auto_missing((row for row, _ in accepted), words))
                unfit = definitions.reject_unfit([(row, zh) for row, zh in accepted if row in eligible], words)
                eligible.difference_update(unfit)
                batch = [(row.kind, row.effect, row.parameter, row.en, zh)
                         for row, zh in accepted if row in eligible]
                saved = self._store.save_auto_batch(
                    str(self._autoRoot / "store.json"), batch, origin) if batch else None
                if saved:
                    words.update(self._store.auto_param_entries())
                    words.update(self._store.auto_popup_entries())
                incomplete = list(self._auto_missing(self._autoPending, words))
            except (LegacyDictError, OSError, ValueError) as exc:
                message = "保存补译失败：" + str(exc)[:120]
                new_reasons.update({row: message for row in rows})
                self._auto_status(message, self._autoPending, new_reasons)
                return
            if saved:
                self._auto_publish()
            new_reasons.update({row: "译名写入后会超过已验证的下拉容量" for row in unfit})
            message = "已保存 %d 条。" % saved["count"] if saved else "本次没有保存新译名。"
            if incomplete:
                message += " 待处理 %d 条。" % len(incomplete)
            pause_reason = self._autoAccountBlocks.get(account) or self._autoAccountBlocks.get(model)
            if pause_reason and self._autoEnabled:
                message += " 自动补译已暂停。"
                if pause_reason != result.message:
                    message += " " + pause_reason
            if result.message:
                message += " " + result.message
            self._auto_status(message + menu_note, incomplete,
                              {row: new_reasons[row] for row in incomplete if row in new_reasons})

        def fail(msg):
            if self._auto_finish(run):
                message = (msg.splitlines() or ["补译未完成"])[0][:220]
                updated = {**self._autoPendingReasons, **{row: message for row in rows}}
                self._auto_status(message, self._autoPending, updated)

        self._run_auto(work, done, run=run, fail=fail)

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
