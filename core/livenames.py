"""只读查询运行中 AE 的效果目录，供效果名称和版本适配使用。

读取前校验 FLT.dll 指纹、虚表和名称读取指令。
布局源自 After-Effects-Plugin-Localizer（MIT, Copyright (c) 2026 verse）。
"""
from __future__ import annotations

import struct
from pathlib import Path

from .adapter import get_profile, match_encoding, nameless, runtime_allowed, supported_text
from .proc import Process, file_version, list_ae_processes, module_digest


def decode_name(raw: bytes, encoding: str) -> str:
    """名称字段(到 NUL)转文字。本构建编码读不动的字节(插件自带 GBK 名、
    中文内部名)按 AE 的显示方式逐字节以 latin-1 读出。"""
    text = raw.split(b"\0", 1)[0]
    try:
        return text.decode(encoding)
    except UnicodeDecodeError:
        return text.decode("latin-1")


def describe(process: dict) -> str:
    folder = Path(process.get("image") or "").parent.name or "AE"
    version = process.get("fileVersion") or "版本未知"
    return f"{folder}({version})"


def current_process(write: bool = False, expected_image=None) -> Process:
    """唯一运行中的 AE;多开、版本未适配、路径不符都拒绝。"""
    processes = list_ae_processes()
    if not processes:
        raise RuntimeError("没有找到正在运行的 AE,请先启动所选 AE")
    if len(processes) != 1:
        raise RuntimeError("检测到多个 AE 进程:" + "、".join(describe(p) for p in processes) + "。请只保留一个 AE 进程")
    process = processes[0]
    version = process.get("fileVersion") or ""
    if not runtime_allowed(version, _data_root_of.get("value")):
        raise RuntimeError(
            f"检测到 {describe(process)},此构建尚未适配实时写入;已验证构建:{supported_text(_data_root_of.get('value'))}。"
            "可先运行「自动识别与适配」。扫描、翻译与写盘功能不受影响"
        )
    target = Process(process["pid"], write)
    if expected_image:
        try:
            if Path(target.image).resolve().casefold() != Path(expected_image).resolve().casefold():
                raise RuntimeError("正在运行的 AE 与所选路径不一致。请启动所选 AE:" + str(expected_image))
            if file_version(target.image) != version:
                raise RuntimeError("打开进程后 AE 版本发生变化,已停止操作")
        except BaseException:
            target.close()
            raise
    return target


# current_process 需要数据根做 profile 查询;backend 在使用前设置。
_data_root_of = {"value": None}


def set_data_root(data_root) -> None:
    _data_root_of["value"] = data_root


def _with_derived_root(profile, certain_path, digest):
    """Use the exact FLT effect-group vtable for a verified build.

    Legacy display-name calibration can persist its fallback stream vtable
    into root_vtable. Re-derive the effect-group type for both reference
    builds and exact, adopted local profiles.
    """
    try:
        import build_profile as bp  # type: ignore
    except ImportError:
        try:
            from runtime import build_profile as bp  # type: ignore
        except ImportError:
            return profile
    try:
        if (profile.enabled and profile.parameter_draw_sha
                and profile.flt_sha == digest):
            derived = bp.parade_vtable(certain_path, digest, allow_unknown=True)
        else:
            derived = bp.parade_vtable(certain_path, digest)
    except (bp.BuildMismatch, OSError, ValueError):
        return profile
    from dataclasses import replace
    return replace(profile, root_vtable=int(derived["vt_rva"]))


class Registry:
    """运行中 AE 的效果注册表视图。构造时完成全部布局校验,任一不符即拒绝。"""

    def __init__(self, p: Process, data_root=None, profile=None):
        self.p = p
        self.data_root = data_root if data_root is not None else _data_root_of.get("value")
        version = file_version(p.image)
        self.modules = p.modules()
        module = next((m for m in self.modules if m["name"].lower() == "flt.dll"), None)
        if not module:
            raise RuntimeError("AE 尚未加载效果模块,请等待启动完成")
        self.base = module["base"]
        self.path = module["path"]
        digest = module_digest(p, self.path)
        self.profile = profile or get_profile(version, digest, self.data_root)
        self.profile = _with_derived_root(self.profile, self.path, digest)
        # 本机适配的 native_dynamic 条目依赖 TDB/U 模块同时一致
        if self.profile.native_dynamic:
            for name, sha in (("tdb.dll", self.profile.tdb_sha), ("u.dll", self.profile.codec_sha)):
                if not sha:
                    continue
                other = next((m for m in self.modules if m["name"].casefold() == name), None)
                if not other or module_digest(p, other["path"]) != sha:
                    raise RuntimeError("本机适配的依赖模块发生变化,请重新验证")
        for rva, expected in (
            (self.profile.name_get, b"\x48\x8d\x41\x10\xc3"),
            (self.profile.match_get, b"\x48\x8d\x41\x40\xc3"),
            (self.profile.category_get, b"\x48\x8d\x41\x60\xc3"),
        ):
            if p.read(self.base + rva, len(expected)) != expected:
                raise RuntimeError("AE 名称字段接口校验失败,未执行写入")
        self.manager = p.u64(self.base + self.profile.manager)

    def records(self) -> list:
        begin, end = struct.unpack("<QQ", self.p.read(self.manager + self.profile.registry_vector, 16))
        if end < begin or (end - begin) % 16 or not 1 <= (end - begin) // 16 < 32768:
            raise RuntimeError("AE 效果目录结构不符,未执行写入")
        vector = self.p.read(begin, end - begin)
        addresses = [a for a in struct.unpack(f"<{len(vector) // 8}Q", vector)[::2] if a]
        rows = []
        # ★ 2026-11-01 性能:1400 条 × 160B 的逐条 RPM 收敛为一次批量读
        #   (aeloc_rpm.dll);旧路径(单条 read)作为回退保留,行为一致。
        #   测试的 fake 进程没有 read_many 属性 → 自动走回退。
        batches = None
        rm = getattr(self.p, "read_many", None)
        if rm is not None:
            try:
                batches = rm([(a, 160) for a in addresses])
            except Exception:
                batches = None      # 回退逐条;失败语义由单条 read 给出
        for i, address in enumerate(addresses):
            data = batches[i] if batches is not None else self.p.read(address, 160)
            rows.append(self._parse_record(address, data))
        key_encoding = match_encoding(self.profile)
        bare = [nameless(r["guard"][16:48], key_encoding) for r in rows]
        self.unnamed = [r["displayName"] for r, b in zip(rows, bare) if b]
        return [r for r, b in zip(rows, bare) if not b]

    def _parse_record(self, address: int, data: bytes) -> dict:
        if struct.unpack_from("<Q", data)[0] != self.base + self.profile.fc_vtable:
            raise RuntimeError("AE 效果目录对象类型不符,未执行写入")
        fields = []
        for start, end_field in ((16, 64), (64, 96), (96, 160)):
            raw = data[start:end_field]
            if b"\0" not in raw:
                raise RuntimeError("AE 效果名称字段未终止,未执行写入")
            fields.append(decode_name(raw, match_encoding(self.profile) if start == 64 else self.profile.encoding))
        return {
            "address": address,
            "displayName": fields[0],
            "matchName": fields[1],
            "category": fields[2],
            "guard": data[:16] + data[64:160],
        }


def read_live(data_root=None, expected_image=None) -> dict:
    """只读目录快照(自检/预览用),不写任何东西。"""
    set_data_root(data_root) if data_root is not None else None
    with (current_process(expected_image=expected_image) if expected_image else current_process()) as p:
        registry = Registry(p, data_root)
        records = registry.records()
        profile = registry.profile
        return {
            "pid": p.pid,
            "creationTime": p.creation_time,
            "image": p.image,
            "version": profile.version,
            "profileSha256": profile.flt_sha,
            "effects": [{k: v for k, v in r.items() if k not in ("address", "guard")} for r in records],
            "unnamedEffects": list(getattr(registry, "unnamed", [])),
        }
