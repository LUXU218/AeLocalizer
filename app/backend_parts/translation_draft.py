"""手动翻译的任务、进度和词典草稿。"""
from __future__ import annotations

import os
import re
from collections import Counter
from pathlib import Path
from typing import Dict, List, Optional

from PySide6.QtCore import Property, Signal, Slot

from core import engine
from core.ai.client import ChatClient
from core.ai.gates import was_historical_translation
from core.ai.pipeline import BudgetExceeded, Cache, Cancelled, TranslateResult, Translator
from core.ai.prompt import TermContext
from core.ai.providers import AIConfig
from core.effects import load_effect_names


_CJK_RE = re.compile(r"[\u4e00-\u9fff]")


class TranslationDraftMixin:
    aiProgressChanged = Signal()
    aiDraftChanged = Signal()

    def _init_translation_draft(self, data_root):
        self._aiProgress = 0
        self._aiProgressText = ""
        self._aiCost = 0.0
        self._aiDraft: List[dict] = []
        self._aiDraftSummary = ""
        self._aiDraftIssue = ""
        self._aiDraftContexts: Dict[str, TermContext] = {}
        self._aiDraftBase = {}
        self._aiDraftScope = None
        self._aiDraftStale = False
        self._translator: Optional[Translator] = None
        self._aiCache = Cache(os.path.join(data_root, "ai-cache.json"))

    def _invalidateAiDraft(self) -> None:
        """勾选范围变化时标记旧草稿，保留现有译文供审阅。"""
        if self._aiDraft and not self._aiDraftStale:
            self._aiDraftStale = True
            self.aiDraftChanged.emit()

    @Property(int, notify=aiProgressChanged)
    def aiProgress(self):
        return self._aiProgress

    @Property(str, notify=aiProgressChanged)
    def aiProgressText(self):
        return self._aiProgressText

    @Property(str, notify=aiProgressChanged)
    def aiCostText(self):
        return "$%.4f" % self._aiCost

    @Property(str, notify=aiDraftChanged)
    def aiDraftSummary(self):
        return self._aiDraftSummary

    @Property(bool, notify=aiDraftChanged)
    def aiDraftStale(self):
        """草稿生成后，插件勾选范围是否变化。"""
        return self._aiDraftStale

    @Property("QVariantList", notify=aiDraftChanged)
    def aiDraft(self):
        return self._aiDraft

    @Property(int, notify=aiDraftChanged)
    def aiDraftCount(self):
        return len(self._aiDraft)

    @Property(int, notify=aiDraftChanged)
    def aiDraftAcceptableCount(self):
        return sum(bool(row.get("zh")) and row.get("status") != "conflict" for row in self._aiDraft)

    @Property(bool, notify=aiDraftChanged)
    def aiDraftCanRetry(self):
        return not self._aiDraftStale and any(
            not row.get("zh") and row["en"] in self._aiDraftContexts for row in self._aiDraft)

    def _terms_for_ai(self) -> Dict[str, Dict[str, object]]:
        """从当前词典选出短术语供 AI 参考，排除已知错译。"""
        try:
            res = self._store.resolve()
        except Exception:
            return {}
        out: Dict[str, Dict[str, object]] = {}
        for k, r in res.items():
            zh = (r.zh or "").strip()
            if not zh or len(zh) > 12:
                continue
            en = (k or "").strip()
            if not en or len(en.split()) > 4:
                continue
            if zh.lower() == en.lower() or was_historical_translation(en, zh):
                continue
            out[en] = {"zh": zh}
        return out

    def _ai_config(self) -> AIConfig:
        return AIConfig(
            provider=self._aiProvider,
            base_url=self._aiBaseUrl,
            model=self._aiModel,
            api_key=self._aiKey,
            batch_size=self._aiBatch,
            budget_usd=self._aiBudget,
        )

    def _ai_scope(self):
        groups = self._inv.selected() if self._inv else ()
        return self._version, self._root, tuple(group.group_id for group in groups)

    def _has_current_translation_inventory(self):
        if self._inv and (not self._inv.ae_version or self._inv.ae_version == self._version):
            return True
        self.toast.emit("warn", "请先扫描当前 AE 版本的插件")
        return False

    @staticmethod
    def _draft_resolutions(resolved, contexts):
        from core.nameeditor import EffectNameLookup

        names = EffectNameLookup({en: row.zh for en, row in resolved.items() if row.zh})
        return {en: resolved.get(names.source_key(en) if context.get("kind") == "effect" else en)
                for en, context in contexts.items()}

    def _start_ai_draft(self, collect, *, retry=False, glossary_exclude=()):
        if self._busy or self.autoTranslationRunning:
            self.toast.emit("warn", "有翻译任务正在进行，请稍候")
            return
        cfg = self._ai_config()
        scope = self._ai_scope()
        base = self._store.resolve()
        glossary = self._terms_for_ai()
        for en in glossary_exclude:
            glossary.pop(en, None)
        old = {row["en"]: row for row in self._aiDraft} if retry else {}
        tr = Translator(cfg, cache=self._aiCache, glossary=glossary)
        self._translator = tr
        self._aiProgress = 0
        self._aiCost = 0.0
        self._aiProgressText = "正在统计待译条目…"
        self.aiProgressChanged.emit()

        def progress(p):
            self._aiProgress = p.percent
            self._aiCost = p.cost_usd
            self._aiProgressText = "%d/%d · %s" % (p.done, p.total, p.message)
            self.aiProgressChanged.emit()

        def work():
            contexts, local = collect()
            pending = [en for en in contexts if en not in local]
            result = TranslateResult()
            if pending:
                problems = cfg.validate()
                if problems:
                    detail = "请先配置翻译服务 · " + problems[0]
                    result.errors.append(detail)
                    result.pending.update(dict.fromkeys(pending, detail))
                else:
                    try:
                        result = tr.translate(pending, contexts=contexts, on_progress=progress)
                    except (BudgetExceeded, Cancelled) as exc:
                        result = exc.result
            return contexts, local, result

        def done(outcome):
            contexts, local, result = outcome
            self._translator = None
            if result.blocking_status or result.service_confirmed:
                self._auto_service_outcome(cfg, result.blocking_status, result.progress.message, explicit=True)
            rows = dict(old)
            received = {}
            for report in result.reports:
                for entry in report.entries:
                    received[entry.en] = {
                        "en": entry.en, "zh": (entry.used_zh or entry.zh) if entry.accepted else "",
                        "status": entry.status, "reason": entry.reason or "",
                    }
            for en, zh in local.items():
                received[en] = {"en": en, "zh": zh, "status": "local", "reason": "来自本地效果名表"}
            for en in contexts:
                rows[en] = received.get(en) or {
                    "en": en, "zh": "", "status": "pending",
                    "reason": result.pending.get(en, "服务未返回此词条"),
                }
            self._aiDraft = sorted(rows.values(), key=lambda row: not bool(row["zh"]))
            if not retry:
                self._aiDraftContexts = contexts
                self._aiDraftBase = self._draft_resolutions(base, contexts)
            self._aiDraftScope = scope
            self._aiDraftStale = scope != self._ai_scope()
            self._aiDraftIssue = (result.progress.message if result.blocking_status else
                                  result.errors[0] if result.errors else "")
            ready = self.aiDraftAcceptableCount
            unfinished = self.aiDraftCount - ready
            self._aiDraftSummary = ("可接受 %d · 待处理 %d · 花费 $%.4f" %
                                    (ready, unfinished, result.progress.cost_usd))
            if self._aiDraftIssue:
                self._aiDraftSummary += " · " + self._aiDraftIssue
            self._aiProgress = result.progress.percent if unfinished else 100
            self._aiProgressText = "还有待处理词条" if unfinished else "完成"
            if not self._aiDraft:
                self._aiDraftSummary = "勾选的插件没有待译条目"
                self._aiProgressText = self._aiDraftSummary
            self.aiDraftChanged.emit()
            self.aiProgressChanged.emit()
            self.toast.emit("warn" if self._aiDraftIssue else "info",
                            self._aiDraftIssue or self._aiDraftSummary)

        def fail(_msg):
            self._translator = None
            self._aiProgressText = "翻译任务未完成"
            self.aiProgressChanged.emit()
            self.toast.emit("error", self._aiProgressText)

        self._run(work, done, _busy_text="正在翻译…", _on_fail=fail, _toast_fail=False)

    @Slot()
    def testAiConnection(self):
        if self._busy:
            self.toast.emit("warn", "有任务正在进行，请等它完成")
            return
        cfg = self._ai_config()
        problems = cfg.validate()
        if problems:
            self.toast.emit("warn", "配置不完整：" + problems[0])
            return

        def probe():
            client = ChatClient(cfg, timeout=30)
            return client.chat([
                {"role": "system", "content": "只回一个词：OK"},
                {"role": "user", "content": "ping"},
            ], max_tokens=8)

        def done(res):
            self.toast.emit("info", "连接成功 · %s · %.1fs" % (res.model or cfg.model, res.elapsed))

        self._run(probe, done, _busy_text="正在测试连接…")

    @Slot()
    def startTranslate(self):
        if not self._has_current_translation_inventory():
            return
        inv = self._inv
        groups = tuple(inv.selected())
        resolved = self._store.resolve()

        def collect():
            from core import nameeditor, paramfilter
            from core.ai.gates import run_gates
            from core.diag import is_placeholder

            contexts = {}
            local = []
            data_dir = Path(__file__).parents[2] / "data"
            continuum = nameeditor.EffectNameLookup(load_effect_names(data_dir / "bcc_zh.json"))
            for row in nameeditor.collect_rows(inv, self._store, groups=groups, verified_only=True):
                if row.locked or _CJK_RE.search(row.en) or (row.zh and row.zh.casefold() != row.en.casefold()):
                    continue
                context = {"kind": "effect", "plugin": row.suite}
                if row.slot:
                    context["gbk_bytes"] = row.slot
                contexts[row.en] = context
                if row.suite == "Continuum":
                    zh = continuum.get(row.en)
                    if zh:
                        local.append({"en": row.en, "zh": zh})

            # The runtime's observation stream can also contain effect titles.
            effect_names = {f.display_name.strip() for g in inv.groups for f in g.files if f.display_name}
            candidates = [en for en in engine.seen_param_names()
                          if en not in effect_names and not is_placeholder(en) and
                          (en not in resolved or resolved[en].zh == en)]
            if candidates:
                hit, _, _ = paramfilter.filter_for_groups(groups, candidates)
                for en in sorted(hit):
                    contexts.setdefault(en, {"kind": "enum" if "|" in en else "param"})
            approved = run_gates(local, world=None, contexts=contexts).accepted
            return contexts, {entry.en: entry.used_zh or entry.zh for entry in approved}

        self._start_ai_draft(collect)

    @Slot()
    def retryDraft(self):
        if self._busy or self.autoTranslationRunning:
            self.toast.emit("warn", "有翻译任务正在进行，请稍候")
            return
        if not self.aiDraftCanRetry or self._aiDraftScope != self._ai_scope():
            self.toast.emit("warn", "请按当前插件勾选重新生成草稿")
            return
        contexts = {row["en"]: self._aiDraftContexts[row["en"]] for row in self._aiDraft
                    if not row.get("zh") and row["en"] in self._aiDraftContexts}
        current = self._draft_resolutions(self._store.resolve(), contexts)
        finished = {en for en, resolution in current.items()
                    if resolution and resolution != self._aiDraftBase.get(en)
                    and (resolution.locked or resolution.zh.casefold() != en.casefold())}
        if finished:
            self._aiDraft = [row for row in self._aiDraft if row["en"] not in finished]
            for en in finished:
                contexts.pop(en)
                self._aiDraftContexts.pop(en, None)
                self._aiDraftBase.pop(en, None)
            self._aiDraftSummary = "已有译文 %d 条 · 待处理 %d 条" % (
                len(finished), self.aiDraftCount - self.aiDraftAcceptableCount)
            self.aiDraftChanged.emit()
        if not contexts:
            return
        self._start_ai_draft(lambda: (contexts, {}), retry=True, glossary_exclude=contexts)

    @Slot()
    def cancelTranslate(self):
        if self._translator:
            self._translator.cancel()
            self.toast.emit("warn", "已请求取消")
        else:
            self.toast.emit("info", "当前没有正在进行的翻译")

    @Slot()
    def acceptDraft(self):
        if self._busy or getattr(self, "_dictionaryClearing", False):
            return
        entries = {}
        remaining = []
        current = self._draft_resolutions(self._store.resolve(), self._aiDraftContexts)
        for row in self._aiDraft:
            en = row["en"]
            if not row.get("zh") or row.get("status") == "conflict":
                remaining.append(row)
            elif en in self._aiDraftBase and current.get(en) != self._aiDraftBase[en]:
                remaining.append(dict(row, status="conflict", reason="生成草稿后该词条已有改动"))
            else:
                entries[en] = row["zh"]
        if entries:
            targets = {}
            for en in entries:
                resolution = current.get(en)
                targets[en] = (resolution.key if resolution and resolution.layer in ("user", "user_locked")
                               else en)
            counts = Counter(targets.values())
            saved = {(targets[en] if counts[targets[en]] == 1 else en): zh for en, zh in entries.items()}
            try:
                self._store.save_user_entries(self._store_path, saved)
            except (OSError, ValueError):
                self.toast.emit("error", "保存词典失败，草稿已保留")
                return
        self._aiDraft = remaining
        for en in entries:
            self._aiDraftContexts.pop(en, None)
            self._aiDraftBase.pop(en, None)
        self._aiDraftSummary = "已接受 %d 条到我的词典" % len(entries)
        if remaining:
            self._aiDraftSummary += " · 待处理 %d 条" % len(remaining)
            if self._aiDraftIssue:
                self._aiDraftSummary += " · " + self._aiDraftIssue
        else:
            self._aiDraftIssue = ""
        if entries:
            self.refreshNames()
            self._hot_reload_notify()
            self._bump_dict()
        self.aiDraftChanged.emit()
        self.stateChanged.emit()
        self.toast.emit("info" if entries else "warn", self._aiDraftSummary)

    @Slot()
    def discardDraft(self):
        if self._busy or not self._aiDraft:
            self.toast.emit("warn", "没有待丢弃的草稿")
            return
        n = len(self._aiDraft)
        self._aiDraft = []
        self._aiDraftContexts = {}
        self._aiDraftBase = {}
        self._aiDraftIssue = ""
        self._aiDraftScope = None
        self._aiDraftStale = False
        self._aiDraftSummary = "已丢弃 %d 条草稿" % n
        self.aiDraftChanged.emit()
        self.toast.emit("info", self._aiDraftSummary)

    @Slot(int, str)
    def setDraftZh(self, row: int, zh: str):
        """编辑某条草稿，并记录重新确认后的词典版本。"""
        if self._busy or row < 0 or row >= len(self._aiDraft):
            return
        zh = (zh or "").strip()
        entry = self._aiDraft[row]
        if entry.get("zh") == zh:
            return
        if entry.get("status") == "conflict":
            en = entry["en"]
            self._aiDraftBase.update(self._draft_resolutions(
                self._store.resolve(), {en: self._aiDraftContexts.get(en, {})}))
        entry.update(zh=zh, status="ok" if zh else "pending", reason="")
        self.aiDraftChanged.emit()
