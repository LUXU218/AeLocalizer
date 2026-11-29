"""效果名编辑器：列出所有插件的效果名 + 当前译文，供用户直接改。

效果名编辑器支持新增译名和修订 AI 译文。

  为什么必须要有：早期一批 AI 翻译质量很差，例如
      BCC Primatte Studio  ->  BCC 镜数幕
      BCC 2D Particles     ->  BCC 镜引粒子
      BCC Brightness-Contrast -> BCC 镜对
  机械修前缀救不了译文本身，只能让用户在这个表里直接改。

数据来源：
  · 插件清单  -> Inventory（当前 AE 版本扫描结果）
  · 当前译文  -> 与运行时共用的效果名映射
  · 槽位长度  -> PiPL name 字段（决定译文能不能放下）
"""
from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Dict, List, Mapping

from .workflow import build_effect_mapping

_CJK = re.compile(r"[\u4e00-\u9fff]")


class EffectNameLookup:
    """精确优先，旧词典的大小写和首尾空白变体只在唯一时命中。"""

    def __init__(self, mapping: Mapping[str, str]):
        self._mapping = mapping
        self._aliases: dict[str, str | None] = {}
        for original in mapping:
            normalized = original.strip().lower()
            if normalized:
                self._aliases[normalized] = None if normalized in self._aliases else original

    def source_key(self, name: str) -> str | None:
        if name in self._mapping:
            return name
        return self._aliases.get(name.strip().lower())

    def get(self, name: str, default: str | None = None) -> str | None:
        original = self.source_key(name)
        return default if original is None else self._mapping[original]


@dataclass
class NameRow:
    """编辑器里的一行。"""

    en: str = ""            # 英文原名（PiPL name）
    zh: str = ""            # 当前译文（空 = 没译）
    slot: int = 0           # PiPL 槽位字节数（0 = 未知）
    file: str = ""          # 文件名
    path: str = ""          # 完整路径
    vendor: str = ""        # 厂商分组
    #: 插件套装名，用作列表分组。
    #:
    #: 取值来自 Inventory 的组 label（去掉 " (478 个效果)" 这种计数尾巴），
    #: 例如 Continuum / MochaPro / Red Giant Universe / Particular / Twirl。
    #: Sapphire 的 10 个组是【分类】不是套装，统一归成 "Sapphire"。
    suite: str = ""
    match_name: str = ""
    locked: bool = False     # 用户锁定过（不再被 AI 覆盖）
    #: 同名的其他文件数（0 = 只有这一个文件）。
    #:
    #: 相同展示名可能来自普通版本和转场预设版本：
    #:   BCC 有 51 个效果存在「普通版 + PrTr 转场预设版」两套 aex，
    #:   例如 BCCBlobsWipe.aex 和 BCCBlobsWipePrTr.aex，
    #:   两者的 PiPL display_name 完全相同。
    #:   原来去重键是 (en, path)，于是编辑器里出现两行一模一样。
    #:   现在按 en 去重（改一条 = 全部同名生效，因为词典就是按 en 存的），
    #:   多出来的文件用 file_count 标注，信息不丢。
    extra_files: int = 0
    name_verified: bool = False  # 至少有一个文件提供了真实 PiPL 名称

    @property
    def gbk_len(self) -> int:
        try:
            return len(self.zh.encode("gbk"))
        except UnicodeEncodeError:
            return 999999

    @property
    def status(self) -> str:
        """ok / empty / long / same"""
        if not self.zh.strip():
            return "empty"
        if self.zh.strip() == self.en.strip():
            return "same"
        if self.slot and self.gbk_len > self.slot:
            return "long"
        return "ok"

    @property
    def status_text(self) -> str:
        return {
            "ok": "正常",
            "empty": "未翻译",
            "long": "超长",
            "same": "同英文",
        }.get(self.status, "")


_COUNT_SUFFIX = re.compile(r"\s*\(\s*\d+\s*个效果\s*\)\s*$")


def suite_of(group) -> str:
    """从 Inventory 组里取「插件套装名」。

    归并插件套装分类并清除统计后缀：
      · label 尾巴上的 " (478 个效果)" 是统计信息，去掉
      · Sapphire 的 10 个组是【分类】（Blur+Sharpen / Distort / Lighting…），
        不是不同套装 —— 统一归成 "Sapphire"，否则同一个套装会被拆成 10 块
      · Adobe 自带的效果在一个叫 "Effects" 的目录里，不是第三方套装，
        统一标成 "Adobe 内置"，免得 218 个自带效果混成一块看不懂的 "Effects"
      · 其它第三方每个 .aex 就是一个插件，用它的组名（≈文件名）刚好
    """
    vendor = (getattr(group, "vendor", "") or "").strip()
    label = _COUNT_SUFFIX.sub("", (getattr(group, "label", "") or "").strip())
    if getattr(group, "builtin_adobe", False):
        return "Adobe 内置"
    if vendor == "Sapphire":
        return "Sapphire"
    return label or vendor or "未分组"


def collect_rows(inv, store, *, only_zh=False, groups=None, verified_only=False) -> List[NameRow]:
    """从插件清单和生效词典生成效果名行。

    翻译任务可以传入选中组，并排除只有文件名作为占位的行。
    """
    if inv is None:
        return []
    lookup = EffectNameLookup(build_effect_mapping(store))
    resolved = store.resolve()
    # ★ 按英文名分组（同一效果可能有多个 aex 文件）
    buckets: Dict[str, List] = {}
    for g in (inv.groups if groups is None else groups):
        for f in g.files:
            en = (f.display_name or "").strip()
            if not en:
                continue
            buckets.setdefault(en, []).append((g, f))

    rows: List[NameRow] = []
    for en, items in buckets.items():
        verified = [(group, plugin) for group, plugin in items if plugin.name_editable]
        if not verified and verified_only:
            continue
        g, f = (verified or items)[0]
        # 按同名真实 PiPL 中最紧的已知槽位提供参考。
        slots = (next((item.length for item in (plugin.strings or ()) if item.key == "name"), 0)
                 for _, plugin in verified)
        slot = min((length for length in slots if length > 0), default=0)
        zh = lookup.get(en, "")
        if only_zh and not _CJK.search(zh or ""):
            continue
        resolution = resolved.get(lookup.source_key(en))
        rows.append(NameRow(
            en=en, zh=zh, slot=slot,
            file=f.file_name, path=f.path,
            vendor=g.vendor or g.label,
            suite=suite_of(g),
            match_name=f.match_name or "",
            locked=bool(resolution and resolution.locked),
            extra_files=max(0, len(items) - 1),
            name_verified=bool(verified),
        ))
    # 先按厂商，再按套装，套装内部按英文名 —— 这样列表里同一个套装是连续的一段，
    # ListView 的 section（按 suite 分组）才能正确显示成一块一块的。
    rows.sort(key=lambda r: (r.vendor.lower(), r.suite.lower(), r.en.lower()))
    return rows


def stats(rows: List[NameRow]) -> Dict[str, int]:
    out = {"total": len(rows), "ok": 0, "empty": 0, "long": 0, "same": 0}
    for r in rows:
        s = r.status
        out[s] = out.get(s, 0) + 1
    return out
