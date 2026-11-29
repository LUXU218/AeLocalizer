"""Read AE's applied effect labels and translate only identified missing terms."""
from __future__ import annotations

from collections import defaultdict
from dataclasses import dataclass, replace
import json
import os
from pathlib import Path
import re
import time
from types import SimpleNamespace

from . import adapter, paramcatalog, paramnative, proc
from .ai.pipeline import BudgetExceeded, Cache, Translator
from .diag import is_placeholder

_CJK = re.compile(r"[\u3400-\u9fff]")
_NUMBER = re.compile(r"-?\d+(?:\.\d+)?(?:\s*[-×x]\s*\d+(?:\.\d+)?)*\s*(?:%|°|st|nd|rd|th|[A-Za-z]{1,6})?", re.I)
_FILE = re.compile(r"\.[a-z][a-z\d]{1,4}(?:$|\s)", re.I)
_KEEP = frozenset({
    "alpha", "rgb", "rgba", "srgb", "ycbcr", "hdr", "lut", "hsl", "hsv",
    "cmyk", "mocha", "mocha ae", "twixtor", "rsmb pro", "cosmo ii",
    "mojo ii", "prores", "dnxhd", "cinema 4d", "aces", "ocio", "exr",
    "png", "jpeg", "tiff", "gpu", "cpu", "fps", "uv", "xyz", "xy", "xz", "yz",
})


@dataclass(frozen=True)
class Term:
    kind: str
    effect: str
    parameter: str
    en: str

    @property
    def scope_key(self):
        return "\x1f".join((self.effect, self.parameter, self.en))

    @property
    def automatic_key(self):
        if self.kind == "enum":
            return self.kind, self.effect, self.parameter, self.en
        return "param", self.effect, self.parameter


def good_label(text: str) -> bool:
    return (2 <= len(text) <= 120 and re.search(r"[A-Za-z]", text) is not None
            and not _CJK.search(text) and not is_placeholder(text)
            and text.casefold() not in _KEEP
            and not _NUMBER.fullmatch(text) and not _FILE.search(text)
            and not any(ch in text for ch in "\\/:|\x1f\x00\n\r")
            and not text.startswith(("<", "%", "{", "ADBE_")))


def _valid_identity(effect, parameter):
    return all(isinstance(value, str) and 0 < len(value) <= 256
               and not any(ch in value for ch in "\x00\x1f\r\n")
               for value in (effect, parameter))


@dataclass(frozen=True)
class MenuDefinition:
    effect: str
    parameter: str
    options: tuple[str, ...]
    encoding: str
    capacity: int
    display_only: bool

    def fits(self, words):
        target = []
        for option in self.options:
            en = option.strip()
            scoped = "\x1f".join((self.effect, self.parameter, en))
            target.append((words.get(scoped) or words.get(en) or option) if en else option)
        try:
            return len("|".join(target).encode(self.encoding)) + 1 <= self.capacity
        except (LookupError, UnicodeError):
            return False


@dataclass(frozen=True)
class MenuEvidence:
    definitions: tuple[MenuDefinition, ...] = ()
    unowned: int = 0
    unconfirmed: int = 0

    def note(self):
        parts = []
        if self.unowned:
            parts.append("当前 AE 会话有 %d 个下拉项尚未确认归属。" % self.unowned)
        if self.unconfirmed:
            parts.append("有 %d 个下拉参数尚未确认完整选项或显示路径，可展开对应菜单后再试。" % self.unconfirmed)
        return " ".join(parts)

    def reject_unfit(self, translated, words):
        """Validate legacy whole-definition capacity using actual original option order."""
        per_menu = defaultdict(list)
        new_words = dict(words)
        for row, zh in translated:
            if row.kind == "enum":
                per_menu[(row.effect, row.parameter)].append(row)
                new_words[row.scope_key] = zh
        unfit = set()
        for menu in self.definitions:
            affected = per_menu.get((menu.effect, menu.parameter), ())
            options = {option.strip() for option in menu.options}
            relevant = {row for row in affected if row.en in options}
            if relevant and not menu.display_only and not menu.fits(new_words):
                unfit.update(relevant)
        return unfit


def terms_with_options(params, snapshot):
    """Use confirmed dropdown rows whose exact owner appears in the requested AE effects."""
    params = set(params)
    terms = set(params)
    valid_params = {(row.effect, row.parameter) for row in params}
    definitions = set()
    unconfirmed = set()
    confirmed_options = set()
    for row in snapshot.get("popup_definitions", ()):
        if not isinstance(row, dict):
            continue
        effect, param = row.get("effect"), row.get("parameter")
        if not _valid_identity(effect, param) or (effect, param) not in valid_params:
            continue
        options, encoding, capacity = row.get("options"), row.get("encoding"), row.get("capacity")
        if (not isinstance(options, list) or len(options) < 2
                or not all(isinstance(option, str) and not any(c in option for c in "|\x00") for option in options)
                or encoding not in ("gbk", "mbcs", "utf8", "utf-8")
                or type(capacity) is not int or capacity < 1):
            unconfirmed.add((effect, param))
            continue
        definitions.add(MenuDefinition(effect, param, tuple(options), encoding, capacity,
                                       row.get("display_only") is True))
        confirmed_options.update((effect, param, option.strip()) for option in options)

    for effect, param, en in confirmed_options:
        if good_label(en):
            terms.add(Term("enum", effect, param, en))

    for row in snapshot.get("scopes", ()):
        if not isinstance(row, dict):
            continue
        effect, param, label = (row.get(key) for key in ("effect", "parameter", "en"))
        if (not _valid_identity(effect, param) or (effect, param) not in valid_params
                or not isinstance(label, str) or not good_label(label)):
            continue
        if row.get("source") == "paint":
            terms.add(Term("enum", effect, param, label))
        elif (effect, param, label) not in confirmed_options:
            unconfirmed.add((effect, param))

    unowned = {row["en"] for row in snapshot.get("rows", ()) if isinstance(row, dict)
               and row.get("kind") == "enum" and isinstance(row.get("en"), str)
               and good_label(row["en"]) and not _valid_identity(row.get("effect"), row.get("parameter"))}
    return sorted(terms, key=lambda x: (x.effect, x.parameter, x.kind, x.en)), MenuEvidence(
        tuple(definitions), len(unowned), len(unconfirmed))


def host_key(row):
    if not isinstance(row, dict):
        return None
    pid, creation, image = row.get("pid"), row.get("creation_time", row.get("ctime")), row.get("image")
    if type(pid) is int and pid > 0 and type(creation) is int and creation > 0 and isinstance(image, str) and image:
        return (pid, creation, os.path.normcase(image).replace("\\", "/"))
    return None


def _check_process(process, expected):
    actual = host_key({"pid": process.pid, "creation_time": process.creation_time, "image": process.image})
    if actual != expected:
        raise RuntimeError("AE 已重新连接，请重新读取")


def menu_snapshot(path, expected_host):
    try:
        snapshot = json.loads(Path(path).read_text(encoding="utf-8"))
        if (expected_host and isinstance(snapshot, dict)
                and host_key(snapshot.get("host")) == expected_host):
            return {key: snapshot[key] for key in ("rows", "scopes", "popup_definitions")
                    if isinstance(snapshot.get(key), list)}
    except (OSError, ValueError):
        pass
    return {}


def parameter_terms(rows, *, expected_effect=None):
    params = []
    for row in rows:
        try:
            owner = json.loads(row["id"])
            en = row["name"]
        except (TypeError, KeyError, ValueError):
            continue
        if not isinstance(owner, list) or len(owner) != 2:
            continue
        effect, parameter = owner
        if (expected_effect is None or effect == expected_effect) and _valid_identity(effect, parameter):
            if isinstance(en, str) and en.strip():
                params.append(Term("param", effect, parameter, en.strip()))
    return params


def foreground_editor(pid):
    """A relay is allowed only while this editor is already in front."""
    try:
        from ctypes import WinDLL, wintypes

        foreground = WinDLL("user32").GetForegroundWindow
        foreground.restype = wintypes.HWND
        return bool(foreground() == proc.main_window(pid))
    except (ImportError, OSError, RuntimeError):
        return False


def current_composition_terms(data_root, capture_path, *, cancelled=None, only_host=None, only_effects=None):
    hosts = proc.list_ae_hosts()
    if len(hosts) != 1:
        raise RuntimeError("请保持一个 AE 编辑窗口，并打开要补译的合成")
    host = hosts[0]
    expected_host = host_key(host)
    version = str(host.get("fileVersion") or "")
    if expected_host is None or not re.fullmatch(r"\d+\.\d+\.\d+\.\d+", version):
        raise RuntimeError("无法确认当前 AE 的进程身份或完整版本")
    with proc.Process(host["pid"], write=False) as process:
        _check_process(process, expected_host)
        try:
            profile = adapter.get_profile(version, data_root=data_root)
        except RuntimeError:
            profile = SimpleNamespace(version=version)
        if only_host is not None and (only_host != expected_host or not foreground_editor(host["pid"])):
            raise RuntimeError("AE 当前不在前台，未读取新增效果")
        result = paramnative.run_native(process, [], action="catalog", timeout=20,
                                        profile=profile, data_root=data_root, read_scope="composition",
                                        cancelled=cancelled, effect_filter=only_effects,
                                        editor_hwnd=proc.main_window(host["pid"]))
    if result.get("error"):
        raise RuntimeError(str(result["error"]))
    comp = result.get("selectionSnapshot")
    if (result.get("readScope") != "composition" or not result.get("projectToken")
            or not isinstance(comp, dict) or type(comp.get("compId")) is not int
            or not isinstance(result.get("parameters"), list)):
        raise RuntimeError("AE 未返回可确认的当前合成")

    params = parameter_terms(result["parameters"])
    if only_effects is not None:
        params = [row for row in params if row.effect in only_effects]
    snapshot = menu_snapshot(capture_path, expected_host) if capture_path else {}
    terms, evidence = terms_with_options(params, snapshot)
    return expected_host, terms, evidence


@dataclass(frozen=True)
class EffectSnapshot:
    signature: tuple
    scan_at: float
    names: dict
    parades: set
    roots: dict
    added: set
    unreadable: frozenset = frozenset()


def new_effect_terms(host, data_root, capture_path, previous, *, cancelled=None):
    """Measure applied roots using the validated read-only parameter catalog."""
    expected_host = host_key(host)
    if expected_host is None:
        raise RuntimeError("无法确认当前 AE 的进程身份")
    with proc.Process(host["pid"], write=False) as process:
        _check_process(process, expected_host)
        options = {"known_names": previous.names if previous else {}}
        try:
            catalog = paramcatalog.ParameterCatalog(process, data_root, **options)
        except RuntimeError as exc:
            if "缺少 TDB 布局" not in str(exc):
                raise
            from .livenames import Registry
            from .paramdiscovery import profile_with_pool

            registry = Registry(process, data_root)
            profile = profile_with_pool(process, registry.profile, deadline=time.monotonic() + 2.0)
            catalog = paramcatalog.ParameterCatalog(process, data_root, profile=profile, **options)
        profile = catalog.profile
        signature = (expected_host, catalog.flt, catalog.tdb, profile.flt_sha, profile.tdb_sha,
                     profile.root_vtable, profile.group_vector, profile.named_map, profile.match_pool,
                     profile.named_tree, profile.named_vector, profile.display_cache, profile.encoding)
        if previous and previous.signature != signature:
            previous = None
        now = time.monotonic()
        if previous is None or now >= previous.scan_at + 12:
            catalog.names = catalog.match_pool()
            parades = catalog.scan_parades(cancelled=cancelled)
            scan_at = now
        else:
            parades = previous.parades
            scan_at = previous.scan_at

        roots = {}
        for address in catalog.roots(parades=parades):
            if cancelled and cancelled():
                raise RuntimeError("读取已取消")
            try:
                guid = process.read(address + 8, 16)
                if guid not in catalog.names:
                    catalog.names = catalog.match_pool()
                effect = catalog.names.get(guid)
                if effect:
                    roots[address] = (effect, process.u64(address + 32))
            except (OSError, RuntimeError):
                continue

        # A newly discovered parade can already hold effects from another
        # project. Require a surviving effect on that layer before charging
        # for a newly observed root. Keep tracked roots for late menu evidence.
        added = set()
        if previous is not None:
            known_layers = {identity[1] for address, identity in roots.items()
                            if previous.roots.get(address) == identity}
            added = {address for address, identity in roots.items()
                     if (previous.roots.get(address) == identity and address in previous.added)
                     or (previous.roots.get(address) != identity and identity[1] in known_layers)}
        params = []
        for address in sorted(added):
            if cancelled and cancelled():
                raise RuntimeError("读取已取消")
            try:
                rows = catalog.rows(roots=[address])
            except (OSError, RuntimeError):
                continue
            for row in rows:
                en = (row.get("pfName") or row.get("name") or "").strip()
                effect, parameter = row.get("effectMatchName"), row.get("matchName")
                if effect == roots[address][0] and _valid_identity(effect, parameter) and en:
                    params.append(Term("param", effect, parameter, en))
        readable = {row.effect for row in params}
        unreadable = frozenset((address, roots[address][0]) for address in added
                               if roots[address][0] not in readable)
        snapshot = EffectSnapshot(signature, scan_at, catalog.names, parades, roots, added, unreadable)
    menus = menu_snapshot(capture_path, expected_host) if capture_path and params else {}
    terms, evidence = terms_with_options(params, menus)
    return snapshot, terms, evidence


def translate_terms(config, glossary, terms, cancelled, on_progress, on_translator):
    """Keep same-spelling terms separate while sharing the request budget."""
    groups = []
    occurrences = defaultdict(int)
    for row in terms:
        index = occurrences[row.en]
        if index == len(groups):
            groups.append({})
        groups[index][row.en] = row
        occurrences[row.en] += 1

    total = len(terms)
    finish = 0
    cost = 0.0
    accepted = []
    issue = ""
    cache = Cache()

    def safe_detail(detail):
        text = detail.splitlines()[0] if detail else "翻译中断"
        if config.api_key:
            text = text.replace(config.api_key, "***")
        return text[:140]

    for group in groups:
        if cancelled.is_set():
            break
        if cost >= config.budget_usd:
            issue = "达到翻译预算上限"
            break
        translator = Translator(replace(config, budget_usd=config.budget_usd - cost),
                                cache=cache, glossary=glossary)
        on_translator(translator)
        if cancelled.is_set():
            translator.cancel()
            break
        contexts = {en: {"kind": row.kind, "effect": row.effect, "parameter": row.parameter}
                    for en, row in group.items()}
        try:
            result = translator.translate(group, contexts=contexts,
                                          on_progress=lambda p: on_progress(finish + p.done, total))
        except BudgetExceeded:
            issue = "达到翻译预算上限"
            break
        except Exception as exc:
            issue = safe_detail(str(exc))
            break
        finish += len(group)
        cost += result.progress.cost_usd
        issue = issue or (safe_detail(result.errors[0]) if result.errors else "")
        for entry in result.accepted_entries:
            row = group.get(entry.en)
            zh = (entry.used_zh or entry.zh).strip()
            if row and _CJK.search(zh) and len(zh) <= 120 and not any(ch in zh for ch in "|\x1f\x00\n\r"):
                accepted.append((row, zh))
    return accepted, issue
