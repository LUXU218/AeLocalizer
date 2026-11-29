"""分批翻译并保留已校验的译文，按实际回包估算预算和上报进度。"""
from __future__ import annotations

import hashlib
import json
import os
import threading
import time
from dataclasses import dataclass, field
from typing import Callable, Dict, Iterable, List, Mapping, NoReturn, Optional

from .client import AIError, ChatClient
from .gates import GateReport, gates_from_text, run_gates
from .prompt import build_messages, PROMPT_VERSION, TermContext
from .providers import AIConfig

#: 粗略单价（美元 / 1M tokens），仅用于预算提示，不追求精确
PRICE_TABLE: Dict[str, tuple] = {
    "deepseek-chat": (0.14, 0.28),
    "deepseek-reasoner": (0.55, 2.19),
    "gpt-4o-mini": (0.15, 0.60),
    "gpt-4o": (2.50, 10.00),
    "qwen-plus": (0.11, 0.28),
    "glm-4-flash": (0.014, 0.014),
    "moonshot-v1-8k": (1.68, 1.68),
}
DEFAULT_PRICE = (0.50, 1.50)
_BLOCKING_HTTP_STATUS = frozenset({401, 402, 403, 404, 429})


class BudgetExceeded(Exception):
    """超出用户设定的花费上限。"""
    result: Optional[TranslateResult] = None


class Cancelled(Exception):
    """用户取消。"""
    result: Optional[TranslateResult] = None


@dataclass
class Progress:
    """一次翻译任务的进度快照（回调给界面）。"""

    done: int = 0
    total: int = 0
    accepted: int = 0
    rejected: int = 0
    shortened: int = 0
    untranslated: int = 0
    cost_usd: float = 0.0
    elapsed: float = 0.0
    current_batch: int = 0
    total_batches: int = 0
    message: str = ""

    @property
    def percent(self) -> int:
        return int(self.done * 100 / self.total) if self.total else 0


@dataclass
class TranslateResult:
    reports: List[GateReport] = field(default_factory=list)
    progress: Progress = field(default_factory=Progress)
    cache_hits: int = 0
    errors: List[str] = field(default_factory=list)
    pending: Dict[str, str] = field(default_factory=dict)
    blocking_status: int = 0

    @property
    def service_confirmed(self) -> bool:
        """An uninterrupted request returned verifiable rows beyond the cache hits."""
        return (not self.blocking_status and not self.errors and not self.pending
                and self.progress.done > self.cache_hits)

    @property
    def accepted_entries(self) -> List:
        out = []
        for r in self.reports:
            out.extend(r.accepted)
        return out


class Cache:
    """磁盘缓存：键 -> 译名。命中即 0 成本。"""

    def __init__(self, path: str = ""):
        self.path = path
        self._data: Dict[str, str] = {}
        self._dirty = False
        if path and os.path.exists(path):
            try:
                with open(path, "r", encoding="utf-8") as f:
                    payload = json.load(f)
                    if isinstance(payload, dict):
                        self._data = payload
            except Exception:
                self._data = {}

    @staticmethod
    def key(
        en: str, plugin: str, glossary_version: str, model: str, *,
        effect: str = "", context: Optional[TermContext] = None,
    ) -> str:
        h = hashlib.sha256()
        context_key = json.dumps(context or {}, ensure_ascii=False, sort_keys=True)
        for part in (en, plugin, glossary_version, model, PROMPT_VERSION, effect, context_key):
            h.update(part.encode("utf-8"))
            h.update(b"\x00")
        return h.hexdigest()[:32]

    def get(self, key: str) -> Optional[str]:
        return self._data.get(key)

    def put(self, key: str, zh: str) -> None:
        self._data[key] = zh
        self._dirty = True

    def pop(self, key: str) -> None:
        """删掉一条（用于清理历史遗留的垃圾译文）。"""
        if key in self._data:
            del self._data[key]
            self._dirty = True

    def flush(self) -> None:
        if not self._dirty or not self.path:
            return
        os.makedirs(os.path.dirname(os.path.abspath(self.path)) or ".", exist_ok=True)
        tmp = self.path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(self._data, f, ensure_ascii=False)
        os.replace(tmp, self.path)
        self._dirty = False

    def __len__(self) -> int:
        return len(self._data)

    def __bool__(self) -> bool:
        # 显式声明：缓存对象恒为真，避免空缓存被 or 短路掉
        return True


def estimate_cost(model: str, prompt_tokens: int, completion_tokens: int) -> float:
    pin, pout = PRICE_TABLE.get(model, DEFAULT_PRICE)
    return (prompt_tokens * pin + completion_tokens * pout) / 1_000_000


class Translator:
    """把一批英文名翻成中文，带缓存、预算、重试、闸门。"""

    def __init__(
        self,
        config: AIConfig,
        *,
        cache: Optional[Cache] = None,
        glossary: Optional[Dict[str, Dict[str, object]]] = None,
        world: Optional[str] = None,
        client: Optional[ChatClient] = None,
    ):
        self.config = config.resolved()
        self.client = client or ChatClient(self.config)
        # ★ 注意：不能写 cache or Cache() —— Cache 实现了 __len__，
        #   空缓存会被判为 falsy，于是每次都新建一个，缓存永远不生效。
        self.cache = cache if cache is not None else Cache()
        self.glossary = glossary or {}
        self.world = world
        self._cancel = threading.Event()

    def cancel(self) -> None:
        self._cancel.set()

    def _glossary_version(self) -> str:
        h = hashlib.sha256()
        for k in sorted(self.glossary):
            term = self.glossary[k]
            h.update(k.encode("utf-8"))
            h.update(b"\x00")
            h.update(str(term.get("zh", "")).encode("utf-8"))
            h.update(b"\x01" if term.get("strict") else b"\x00")
        return h.hexdigest()[:16]

    def translate(
        self,
        names: Iterable[str],
        *,
        plugin: str = "",
        effect: str = "",
        contexts: Optional[Mapping[str, TermContext]] = None,
        on_progress: Optional[Callable[[Progress], None]] = None,
    ) -> TranslateResult:
        names = [n for n in dict.fromkeys(names) if n]
        result = TranslateResult()
        prog = result.progress
        prog.total = len(names)
        t0 = time.monotonic()

        gver = self._glossary_version()
        contexts = contexts or {}
        cache_keys = {
            n: Cache.key(n, plugin, gver, self.config.model, effect=effect, context=contexts.get(n))
            for n in names
        }
        def record(report: GateReport) -> None:
            if report.entries:
                result.reports.append(report)
                prog.done += len(report.entries)
                prog.accepted += len(report.accepted)
                prog.rejected += report.rejected
                prog.shortened += report.shortened
                prog.untranslated += report.untranslated

        def finish(message: str) -> TranslateResult:
            try:
                self.cache.flush()
            except OSError:
                result.errors.append("本次译文缓存暂时无法保存。")
            prog.elapsed = time.monotonic() - t0
            prog.message = message
            if on_progress:
                on_progress(prog)
            return result

        def interrupted(error: BudgetExceeded | Cancelled) -> NoReturn:
            reason = str(error)
            reviewed = {entry.en for rep in result.reports for entry in rep.entries}
            for name in names:
                if name not in reviewed:
                    result.pending.setdefault(name, reason)
            result.errors.append(reason)
            error.result = finish(reason)
            raise error

        # Revalidate all cached entries so a bad cached result can be requested again.
        cached_items = []
        for n, key in cache_keys.items():
            hit = self.cache.get(key)
            if isinstance(hit, str):
                cached_items.append({"en": n, "zh": hit})
            elif hit is not None:
                self.cache.pop(key)
        cached_report = run_gates(
            cached_items, world=self.world, glossary=self.glossary, contexts=contexts)
        accepted_cache = cached_report.accepted
        cached_names = {entry.en for entry in accepted_cache}
        for entry in cached_report.entries:
            if not entry.accepted:
                self.cache.pop(cache_keys[entry.en])
        cached_report.entries = accepted_cache
        cached_report.total = result.cache_hits = len(accepted_cache)
        cached_report.rejected = cached_report.untranslated = 0
        record(cached_report)
        pending = [n for n in names if n not in cached_names]

        if on_progress:
            on_progress(prog)
        if not pending:
            return finish("全部命中缓存")

        batch_size = max(1, self.config.batch_size)
        batches = [(pending[i:i + batch_size], 0) for i in range(0, len(pending), batch_size)]
        prog.total_batches = len(batches)

        for bi, (batch, first_attempt) in enumerate(batches, 1):
            prog.current_batch = bi
            missing = batch
            reason = ""
            status = 0
            short_repair = set()
            for attempt in range(first_attempt, 2):
                if self._cancel.is_set():
                    interrupted(Cancelled("用户已取消翻译。"))
                if prog.cost_usd >= self.config.budget_usd:
                    interrupted(BudgetExceeded(
                        "已估算花费 $%.4f，达到预算上限 $%.2f。" % (
                            prog.cost_usd, self.config.budget_usd)))
                action = "正在翻译" if attempt == 0 else "正在补译本批漏项"
                prog.message = f"{action}第 {bi}/{len(batches)} 批（{len(missing)} 条）"
                if on_progress:
                    on_progress(prog)
                request_contexts = {**contexts, **{
                    en: {**contexts[en], "repair_short": True} for en in short_repair}}
                messages = build_messages(
                    missing, plugin=plugin, effect=effect, contexts=request_contexts, glossary=self.glossary)
                try:
                    res = self._call_with_retry(messages)
                except Cancelled as exc:
                    interrupted(exc)
                except AIError as exc:
                    reason = str(exc) or "翻译服务请求失败。"
                    if self.config.api_key:
                        reason = reason.replace(self.config.api_key, "***")
                    status = exc.status
                    break

                prog.cost_usd += estimate_cost(
                    self.config.model, res.usage.prompt_tokens,
                    res.usage.completion_tokens)
                report = gates_from_text(
                    res.text, world=self.world, glossary=self.glossary, expected=missing, contexts=contexts)
                # Correct only rejected short labels with a real control identity;
                # never re-request a row that passed. This uses the same bounded
                # retry already available to this batch for missing entries.
                short_repair = {
                    entry.en for entry in report.entries
                    if attempt == 0 and entry.reason.startswith("译文过短")
                    and (contexts.get(entry.en) or {}).get("kind") in ("param", "checkbox", "enum")
                    and contexts[entry.en].get("effect") and contexts[entry.en].get("parameter")
                }
                if short_repair:
                    report.entries = [entry for entry in report.entries if entry.en not in short_repair]
                    report.rejected -= len(short_repair)
                    report.total -= len(short_repair)
                record(report)
                for entry in report.accepted:
                    self.cache.put(cache_keys[entry.en], entry.zh)
                returned = {entry.en for entry in report.entries}
                missing = [n for n in missing if n not in returned]
                reason = ("翻译服务返回的译文格式不正确。" if report.parse_error
                          else "部分译文过短，未取得完整译名。" if short_repair
                          else "翻译服务遗漏、重复或改写了原文。")
                if prog.cost_usd > self.config.budget_usd:
                    interrupted(BudgetExceeded(
                        "已估算花费 $%.4f，超过预算上限 $%.2f。" % (
                            prog.cost_usd, self.config.budget_usd)))
                if self._cancel.is_set():
                    interrupted(Cancelled("用户已取消翻译。"))
                if not missing:
                    break
                if getattr(res, "finish_reason", "") == "length":
                    reason = "翻译服务的输出达到上限。"
                    if attempt == 0 and len(batch) > 1:
                        # Split only unresolved names and keep each name's remaining attempt.
                        width = (len(batch) + 1) // 2
                        queued = [(missing, 1), *batches[bi:]]
                        batches[bi:] = [
                            (rows[i:i + width], next_attempt)
                            for rows, next_attempt in queued
                            for i in range(0, len(rows), width)
                        ]
                        prog.total_batches = len(batches)
                        missing = []
                        break

            if missing:
                result.pending.update(dict.fromkeys(missing, reason))
                result.errors.append(f"第 {bi} 批有 {len(missing)} 条待处理。{reason}")
            if status in _BLOCKING_HTTP_STATUS:
                result.blocking_status = status
                for rows, next_attempt in batches[bi:]:
                    prefix = "尚未重试。" if next_attempt else "尚未发送。"
                    result.pending.update(dict.fromkeys(rows, prefix + reason))
                return finish(reason)
            if on_progress:
                on_progress(prog)

        return finish("部分词条待处理" if result.pending else "完成")

    def _call_with_retry(self, messages, *, attempts: int = 3):
        delay = 1.0
        last: Optional[AIError] = None
        for i in range(attempts):
            if self._cancel.is_set():
                raise Cancelled("用户已取消翻译。")
            try:
                return self.client.chat(messages)
            except AIError as exc:
                last = exc
                if not exc.retryable or i == attempts - 1:
                    raise
                if self._cancel.wait(delay):
                    raise Cancelled("用户已取消翻译。") from None
                delay *= 2
        raise last or AIError("未知错误")
