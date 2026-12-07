"""生成引擎使用的参数名、下拉值和术语修正词典。"""
from __future__ import annotations

import json
import os
import time
from dataclasses import dataclass
from typing import Dict, Optional, Set

from .native_backend import selected

#: 引擎认的词典文件名（guard_uni 的 _find_dict_dir 就是找它）
DICT_FILE = "extra_overrides.json"
#: 引擎优先认的加密版（目录解析先看 .dat）
DICT_DAT = "extra_overrides.dat"
EFFECT_SCOPE_KEY = "\x1fplugin_scope"

#: 枚举词典（下拉值通道）—— 必须同时放到我们的目录，
#: 否则引擎只看到硬编码的 338 条，大量枚举词会丢失（实测教训）
ENUM_BASE = "enum_fill_20261011"
ENUM_DAT = ENUM_BASE + ".dat"

#: 术语修正层（优先级最高的那一层，见 core/termfix.py）
from .termfix import TERM_FIX_DAT, clear_term_fix, write_term_fix  # noqa: E402


@dataclass
class DictBuildResult:
    """一次引擎词典生成的结果。"""

    path: str = ""
    entries: int = 0
    total: int = 0
    dropped: int = 0
    #: 枚举词典条数（下拉值通道）
    enum_entries: int = 0
    #: 枚举词典是否就绪
    enum_ready: bool = False
    #: 术语修正层条数（term_fix.dat）
    term_fix: int = 0
    #: 实际发布的 extra_overrides.json 字节 SHA-256
    payload_sha256: str = ""

    def summary(self) -> str:
        if not self.total:
            return "引擎词典 0 条"
        base = "引擎词典 %d 条" % self.entries
        if self.dropped:
            base += "（已排除 %d 条）" % self.dropped
        if self.enum_ready:
            base += " · 下拉值 %d 条" % self.enum_entries
        else:
            base += " · 下拉值词典缺失"
        if self.term_fix:
            base += " · 术语修正 %d 条" % self.term_fix
        return base


def build_engine_dict(
    entries: Dict[str, str],
    out_dir: str,
    *,
    drop_keys: Optional[Set[str]] = None,
    effect_scope: Optional[Set[str]] = None,
    scoped_in_payload: bool = False,
    fallback_terms: bool = True,
    effect_titles: Optional[dict] = None,
) -> DictBuildResult:
    """把译名表写到引擎词典目录，可按名称排除指定词条。"""
    res = DictBuildResult(total=len(entries))
    data = entries
    if drop_keys:
        data = {k: v for k, v in entries.items() if k not in drop_keys}
        res.dropped = len(entries) - len(data)

    os.makedirs(out_dir, exist_ok=True)
    path = os.path.join(out_dir, DICT_FILE)
    # Concurrent readers (managed runtime) must never observe a truncated or
    # half-written override file. Unique temp + fsync + Windows sharing retry.
    import hashlib
    import uuid

    payload = dict(data)
    if effect_scope is not None:
        payload[EFFECT_SCOPE_KEY] = sorted(effect_scope)
    if scoped_in_payload:
        payload["\x1fscoped_popup_in_payload"] = True
    if effect_titles is not None:
        payload["\x1feffect_titles"] = effect_titles
    blob = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    res.payload_sha256 = hashlib.sha256(blob).hexdigest()
    native = selected()
    if native is not None:
        native.publish_dictionary(path, blob)
    else:
        tmp = path + ".tmp." + uuid.uuid4().hex
        with open(tmp, "wb") as f:
            f.write(blob)
            f.flush()
            os.fsync(f.fileno())
        for i in range(40):
            try:
                os.replace(tmp, path)
                break
            except PermissionError:
                if i == 39:
                    raise
                time.sleep(0.02)

    # ★ 必须同时写 .dat：引擎的目录解析把 .dat 放在外层循环，
    #   只写 .json 抢不到它自己目录里的全量 .dat（实测确认）。
    from .legacy.writer import write_dat

    general_words = {k: v for k, v in data.items() if "\x1f" not in k}
    write_dat(general_words, os.path.join(out_dir, DICT_DAT))

    # ★★ 枚举词典也必须补一份（实测教训）：
    #   设置 SAPPHIRE_CN_DICT 后引擎从我们目录读 enum_fill_20261011，
    #   那里没有 -> 枚举表只剩硬编码 338 条（原版 11713 条），
    #   "Texture Only" / "Mult" 这类下拉值全部丢失。
    res.enum_entries = _ensure_enum_dict(out_dir, general_words, fallback_terms=fallback_terms)
    res.enum_ready = res.enum_entries > 0

    # ★★ 术语修正层必须每次重建都重写一遍：
    #   它在引擎的合并顺序里排第一（WIN.build_dict 用 setdefault），
    #   是唯一能压住 extra_overrides 里历史错译的位置。只写 extra_overrides
    #   的话，下一次重建又会把 "Glow = 发光" 这类错条目翻出来。
    try:
        if fallback_terms:
            res.term_fix = write_term_fix(out_dir)
        else:
            clear_term_fix(out_dir)
    except Exception:
        res.term_fix = 0

    res.path = path
    res.entries = len(data)
    return res


def _ensure_enum_dict(out_dir: str, words: Dict[str, str], *, fallback_terms: bool = True) -> int:
    """保证 out_dir 里有完整的枚举词典。返回写入的条数（失败返回 0）。

    ★ 为什么枚举词典必须单独处理（实测教训，两次踩坑）：
      ① 引擎的枚举通道按【单词】查表（不是整串）：
            enumLookup(parts[pi])   // 逐词
         所以整串译文对下拉值无效，必须保证【每个单词】都在表里。
      ② 设置 SAPPHIRE_CN_DICT 后，引擎从【我们自己的目录】读
         enum_fill_20261011.dat。那里没有 -> 枚举表只剩硬编码的 338 条
         （原版 11,713 条），"Texture Only" / "Mult" 这类词全部丢失。

    做法：从引擎原目录复制基础表，再合并词典里所有单词级译名。
    """
    dst = os.path.join(out_dir, ENUM_DAT)
    try:
        from .legacy.reader import read_dict_file
        from .legacy.writer import write_dat

        base: Dict[str, str] = {}
        src = os.environ.get("AELOC_LEGACY_ENUM_PATH", "").strip()
        if fallback_terms and os.path.isfile(src):
            try:
                base = read_dict_file(src) or {}
            except Exception:
                base = {}

        native = selected()
        if native is not None:
            from .legacy.dict_key import DICT_KEY

            count = native.write_enum_dictionary(dst, list(base.items()), list(words.items()), DICT_KEY)
            if not count and not fallback_terms and os.path.isfile(dst):
                os.remove(dst)
            return count

        merged = dict(base)
        for k, v in words.items():
            if not k or not v:
                continue
            # 枚举通道只查单词；整串条目对下拉值无效
            if "|" in k:
                continue
            merged[k] = v

        if not merged:
            if not fallback_terms and os.path.isfile(dst):
                os.remove(dst)
            return 0
        write_dat(merged, dst)
        return len(merged)
    except Exception:
        return 0


#: 词典条数缓存 {(路径, mtime): 条数}
_READY_CACHE: dict = {}


def _cached_count(p: str) -> int:
    """按文件修改时间缓存条数，避免每次刷新引擎状态都重读词典。"""
    try:
        sig = (p, os.path.getmtime(p))
    except OSError:
        return 0
    hit = _READY_CACHE.get(sig)
    if hit is not None:
        return hit
    try:
        from .legacy.reader import read_dict_file

        n = len(read_dict_file(p))
    except Exception:
        n = 0
    _READY_CACHE.clear()
    _READY_CACHE[sig] = n
    return n


def enum_dict_ready(out_dir: str) -> int:
    """枚举词典就绪则返回条数。"""
    p = os.path.join(out_dir, ENUM_DAT)
    if not os.path.exists(p):
        return 0
    return _cached_count(p)


def clear_engine_dict(out_dir: str) -> bool:
    """清掉引擎词典（让引擎下次启动时读不到译名 -> 全英文）。

    ★ 枚举词典也要清 —— 否则下拉值仍是中文，与"全部还原"的语义不符。
    """
    ok = clear_term_fix(out_dir)
    for name in (DICT_FILE, DICT_DAT, ENUM_DAT):
        p = os.path.join(out_dir, name)
        if os.path.exists(p):
            try:
                os.remove(p)
            except OSError:
                ok = False
    return ok


_DICT_READY_CACHE: dict = {}


def engine_dict_ready(out_dir: str) -> int:
    """Count the managed JSON entries, including scoped translations."""
    for filename in (DICT_FILE, DICT_DAT):
        path = os.path.join(out_dir, filename)

        try:
            st = os.stat(path)
            sig = (filename, st.st_mtime_ns, st.st_size)
            hit = _DICT_READY_CACHE.get(out_dir)
            if hit and hit[0] == sig:
                return hit[1]
            with open(path, "rb") as file:
                data = file.read()
            if filename == DICT_FILE:
                obj = json.loads(data)
            else:
                from .legacy.writer import decrypt_legacy

                obj = decrypt_legacy(data)
        except Exception:
            continue
        if isinstance(obj, dict):
            count = sum(bool(key) and not key.startswith("\x1f") and isinstance(value, str) and bool(value)
                        for key, value in obj.items())
            _DICT_READY_CACHE[out_dir] = (sig, count)
            return count
    return 0
