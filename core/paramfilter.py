"""按插件归属过滤参数名（反向算法）。"""
from __future__ import annotations

import os
from typing import Iterable, List, Sequence, Set, Tuple

from ._rust_core import matching_parameter_names

#: 单文件大小上限
MAX_FILE_BYTES = 48 * 1024 * 1024
#: 总扫描预算
MAX_TOTAL_BYTES = 96 * 1024 * 1024
MAX_FILES = 400

def matched_by_files(
    paths: Sequence[str],
    names: Iterable[str],
    *,
    max_bytes: int = MAX_TOTAL_BYTES,
    max_files: int = MAX_FILES,
) -> Tuple[Set[str], bool]:
    """逐文件匹配可打印的 ASCII 参数名，返回命中集合和预算截断状态。"""
    want: Set[str] = {n for n in names if n and 2 <= len(n) <= 80}
    if not want:
        return set(), False

    ascii_names = {name.encode("ascii") for name in want if name.isascii()}
    found: Set[str] = set()
    used_bytes = 0
    used_files = 0
    truncated = False

    for p in paths:
        if not p or not p.lower().endswith(".aex"):
            continue
        try:
            size = os.path.getsize(p)
        except OSError:
            continue
        if size > MAX_FILE_BYTES:
            continue
        if used_files >= max_files or used_bytes + size > max_bytes:
            truncated = True
            break
        try:
            with open(p, "rb") as f:
                data = f.read()
        except OSError:
            continue
        used_files += 1
        used_bytes += size

        found.update(name.decode("ascii") for name in matching_parameter_names(data, ascii_names))
        if len(found) == len(want):
            break

    return found, truncated


def filter_for_groups(groups, names: Iterable[str]) -> Tuple[Set[str], Set[str], bool]:
    """按勾选的插件组过滤参数名。返回 (命中, 未归属, 是否截断)。

    ★ 截断时的保守策略（2026-10-22）：
      扫描预算不够覆盖勾选插件的全部文件时，无法可靠判断归属。
      这时候【把所有名字都算进来】而不是返回 0 条 ——
      因为这些名字本来就可能属于勾选的插件，漏掉会让人以为「没有参数要翻」。
      （典型场景：用户点全选 60 组 = 848MB，预算 96MB 扫不完。）
    """
    names = list(names)
    paths: List[str] = []
    for g in groups:
        for f in g.files:
            paths.append(f.path)
    hit, truncated = matched_by_files(paths, names)
    if truncated:
        # 预算不足 -> 保守：全部包含，宁可多翻不可漏翻
        return set(names), set(), True
    miss = set(names) - hit
    return hit, miss, False
