"""Read AE's applied effect labels and translate only identified missing terms."""
from __future__ import annotations

from collections import defaultdict
from dataclasses import dataclass, field, replace
import json
import os
from pathlib import Path
import re
import threading
import time
from types import SimpleNamespace
import uuid

from . import adapter, paramnative, proc
from .ai.pipeline import BudgetExceeded, Cache, Cancelled, Translator
from .diag import is_placeholder

_LANGUAGE_TEST_MARKER = re.compile(r"(?:[0-9]+\.\s*)?AELOC_LANGUAGE_(?:[01]|OWNED)", re.I)
_CJK = re.compile(r"[\u3400-\u9fff]")
_NUMBER = re.compile(r"-?\d+(?:\.\d+)?(?:\s*[-×x]\s*\d+(?:\.\d+)?)*\s*(?:%|°|st|nd|rd|th|[A-Za-z]{1,6})?", re.I)
_FILE = re.compile(r"\.[a-z][a-z\d]{1,4}(?:$|\s)", re.I)
_FILTER_CODE = re.compile(r"CC[0-9]{2}[BCGMRY]", re.I)
# Registered raster and pixel-aspect labels are identifiers, not prose.
_VIDEO_FORMAT = re.compile(r"(?:HDV 1080/)?DVCPRO HD (?:720|1080) \([0-9]+(?:\.[0-9]+)?\)", re.I)
_COMPOUND = re.compile(r"[A-Za-z][A-Za-z0-9 -]*(?:/[ A-Za-z0-9-]+)+")
# Exact display names and IDs verified in AE with compatible BCC builds.
# Keep these local suggestions scoped; never turn them into general aliases.
_VERIFIED_BCC = {
    ("BCC3Film Damage", "BCC3Film Damage-5310480", "Color On"): "启用颜色",
    ("BCC3Film Damage", "BCC3Film Damage-5310481", "Flicker On"): "启用闪烁",
    ("BCC3Film Damage", "BCC3Film Damage-5310488", "Shake On"): "启用抖动",
    ("BCC3Film Damage", "BCC3Film Damage-5310494", "Grain On"): "启用颗粒",
    ("BCC3Film Damage", "BCC3Film Damage-5310478", "Dirt On"): "启用污渍",
    ("BCC3Film Damage", "BCC3Film Damage-5310477", "Hair On"): "启用毛发",
    ("BCC3Film Damage", "BCC3Film Damage-5310479", "Scratches On"): "启用划痕",
    ("BCC3Sphere", "BCC3Sphere-0005", "Faces"): "显示面",
    ("BCC Pan and Zoom", "BCC Pan and Zoom-0862", "Source"): "来源",
    ("BCC Pan and Zoom", "BCC Pan and Zoom-0863", "Source"): "来源",
    ("BCC Pan and Zoom", "BCC Pan and Zoom-0867", "Quality"): "品质",
    ("BCC3Sphere", "BCC3Sphere-0036", "Source"): "光源",
    ("BCC3Sphere", "BCC3Sphere-0055", "Source"): "光源",
    ("BCC3Sphere", "BCC3Sphere-0074", "Source"): "光源",
    ("BCC_DUALGRADIENT", "BCC_DUALGRADIENT-1000", "Color 1"): "颜色 1",
    ("BCC_DUALGRADIENT", "BCC_DUALGRADIENT-1005", "Color 2"): "颜色 2",
    ("BCC4Color Choker", "BCC4Color Choker-7929862", "Red Input Black"): "红色输入黑场",
    ("BCC4Color Choker", "BCC4Color Choker-7929863", "Red Input White"): "红色输入白场",
    ("BCC4Color Choker", "BCC4Color Choker-7929868", "Red Choke 1"): "红色收缩 1",
    ("BCC4Color Choker", "BCC4Color Choker-7929870", "Red Choke Mode"): "红色收缩模式",
    ("BCC4Color Choker", "BCC4Color Choker-7929871", "Red Post Blur"): "红色后置模糊",
    ("BCC Particle Illusion", "BCC Particle Illusion-11993108", "Transform / Tracking"): "变换／跟踪",
    ("BCC Particle Illusion", "BCC Particle Illusion-11993146", "Offset Mask / Text"): "偏移蒙版／文本",
    ("BCC Particle Illusion", "BCC Particle Illusion-11993150", "Mask/Text Layer"): "蒙版／文本图层",
    ("BCC Particle Illusion", "BCC Particle Illusion-11993154", "Emission Mask / Text"): "发射蒙版／文本",
}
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
    display_verified: bool = field(default=False, compare=False)

    @property
    def scope_key(self):
        return "\x1f".join((self.effect, self.parameter, self.en))

    @property
    def automatic_key(self):
        if self.kind in ("enum", "checkbox"):
            return self.kind, self.effect, self.parameter, self.en
        return "param", self.effect, self.parameter


def good_label(text: str, *, owned: bool = False, display_verified: bool = False) -> bool:
    compound = owned and " " in text and _COMPOUND.fullmatch(text)
    return (2 <= len(text) <= 120 and re.search(r"[A-Za-z]", text) is not None
            and not _CJK.search(text) and (not is_placeholder(text) or (owned and display_verified))
            and not _LANGUAGE_TEST_MARKER.fullmatch(text.strip())
            and not _FILTER_CODE.fullmatch(text.strip())
            and ("/" not in text or compound)
            and text.casefold() not in _KEEP
            and not _NUMBER.fullmatch(text) and not _FILE.search(text)
            and not any(ch in text for ch in "\\:|\x1f\x00\n\r")
            and not text.startswith(("<", "%", "{", "ADBE_")))


def local_label(row):
    if row.kind in ("param", "checkbox"):
        fixed = _VERIFIED_BCC.get((row.effect, row.parameter, row.en))
        if fixed is not None:
            return fixed
        if row.display_verified and _valid_identity(row.effect, row.parameter):
            # Numbered controls of these types use the same AE terminology,
            # but must first be confirmed as user-facing, not internal slots.
            numbered = re.fullmatch(r"(Color|Point|Layer|Angle) (\d+)", row.en)
            if numbered:
                word = {"Color": "颜色", "Point": "点", "Layer": "图层", "Angle": "角度"}
                return word[numbered[1]] + " " + numbered[2]
    return None


def keep_original(row):
    return row.kind == "enum" and _VIDEO_FORMAT.fullmatch(row.en) is not None


def good_term(row):
    return not keep_original(row) and (local_label(row) is not None or good_label(
        row.en, owned=_valid_identity(row.effect, row.parameter), display_verified=row.display_verified))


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
    known_not_queued: int = 0

    def note(self):
        parts = []
        if self.unowned:
            parts.append("当前 AE 会话有 %d 种下拉文字尚未确认归属（不含已有归属的文字和滤镜编号），可展开对应菜单后再试。" % self.unowned)
        if self.known_not_queued:
            parts.append("另有 %d 种下拉文字已识别归属，但不在本次补译队列。" % self.known_not_queued)
        if self.unconfirmed:
            parts.append("有 %d 个下拉参数尚未确认完整选项或显示路径，可展开对应菜单后再试。" % self.unconfirmed)
        return " ".join(parts)

    def contextual_labels(self, rows):
        """Resolve compact labels from their entire verified dropdown, not the plugin name."""
        choices = defaultdict(list)
        for menu in self.definitions:
            choices[(menu.effect, menu.parameter)].append(menu)
        labels = {}
        for row in rows:
            if row.kind != "enum":
                continue
            definitions = choices[(row.effect, row.parameter)]
            inferred = []
            for menu in definitions:
                family = {opt.strip().casefold() for opt in menu.options if opt.strip()}
                en = row.en.casefold()
                zh = None
                if {"in", "out", "in & out", "out & in"} <= family:
                    zh = {"in": "入", "out": "出", "in & out": "先入后出",
                          "out & in": "先出后入"}.get(en)
                elif family == {"auto", "pct. done"}:
                    zh = {"auto": "自动", "pct. done": "完成率"}.get(en)
                inferred.append(zh if en in family else None)
            if inferred and inferred[0] is not None and len(set(inferred)) == 1:
                labels[row] = inferred[0]
        return labels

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


def observed_effects(payload):
    effects = payload.get("observedEffects", ())
    return {item for item in effects if _valid_identity(item, item)} if isinstance(effects, list) else set()


def terms_with_options(params, snapshot, *, effects=()):
    """Use verified AE captions and dropdown options from the requested effects."""
    params = set(params)
    effects = set(effects) | {row.effect for row in params}
    captions = defaultdict(set)
    native_names = {(row.effect, row.parameter, row.en) for row in params if row.kind == "param"}
    for observed in snapshot.get("rows", ()):
        if not isinstance(observed, dict) or observed.get("kind") not in ("param", "checkbox"):
            continue
        effect, parameter, en = (observed.get(key) for key in ("effect", "parameter", "en"))
        if (not _valid_identity(effect, parameter) or effect not in effects
                or not isinstance(en, str)):
            continue
        # A broad spelling heuristic cannot decide whether Color 8 is a real
        # control. Accept an otherwise filtered label only when it was painted
        # or its exact identity and text agree with AE's live catalog.
        verified = observed.get("painted") is True or (effect, parameter, en) in native_names
        candidate = Term(observed["kind"], effect, parameter, en, display_verified=verified)
        if good_term(candidate):
            captions[effect, parameter].add(candidate)
    # A checkbox can draw a caption even when the native parameter list has
    # an empty name or a different name for that control.
    displayed = {}
    for owner, rows in captions.items():
        # A single control may paint its parameter title and a separate checkbox
        # caption. Treat them as two verified labels, not contradictory readings.
        by_kind = defaultdict(set)
        for row in rows:
            by_kind[row.kind].add(row)
        if all(len(matches) == 1 for matches in by_kind.values()):
            displayed[owner] = rows
    terms = {row for row in params if row.kind == "enum" or (row.effect, row.parameter) not in displayed}
    for rows in displayed.values():
        terms.update(rows)
    valid_params = {(row.effect, row.parameter) for row in terms}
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
        if good_label(en, owned=True):
            terms.add(Term("enum", effect, param, en))

    for row in snapshot.get("scopes", ()):
        if not isinstance(row, dict):
            continue
        effect, param, label = (row.get(key) for key in ("effect", "parameter", "en"))
        if (not _valid_identity(effect, param) or (effect, param) not in valid_params
                or not isinstance(label, str) or not good_label(label, owned=True)):
            continue
        if row.get("source") == "paint":
            terms.add(Term("enum", effect, param, label))
        elif (effect, param, label) not in confirmed_options:
            unconfirmed.add((effect, param))

    known_menu_text = {row.en for row in terms if row.kind == "enum"}
    # Same-session paint evidence can explain a raw label even when its
    # parameter is outside this request. Never add that parameter to terms.
    known_session_text = known_menu_text | {
        row["en"] for row in snapshot.get("scopes", ()) if isinstance(row, dict)
        and row.get("source") == "paint" and isinstance(row.get("en"), str)
        and _valid_identity(row.get("effect"), row.get("parameter"))
    }
    raw_labels = {row["en"] for row in snapshot.get("rows", ()) if isinstance(row, dict)
                  and row.get("kind") == "enum" and isinstance(row.get("en"), str)
                  and good_label(row["en"])
                  and not _valid_identity(row.get("effect"), row.get("parameter"))}
    unowned = raw_labels - known_session_text
    known_not_queued = (raw_labels & known_session_text) - known_menu_text
    return sorted(terms, key=lambda x: (x.effect, x.parameter, x.kind, x.en)), MenuEvidence(
        tuple(definitions), len(unowned), len(unconfirmed), len(known_not_queued))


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
        return bool(paramnative.host_has_foreground(pid) and proc.main_window(pid))
    except RuntimeError:
        return False


def _capture_profile(host, data_root):
    version = str(host.get("fileVersion") or "")
    if not re.fullmatch(r"\d+\.\d+\.\d+\.\d+", version):
        raise RuntimeError("无法确认当前 AE 的完整版本")
    try:
        return adapter.get_profile(version, data_root=data_root)
    except RuntimeError:
        return SimpleNamespace(version=version)


def current_composition_terms(data_root, capture_path, *, cancelled=None, only_host=None, only_effects=None):
    hosts = proc.list_ae_hosts()
    if len(hosts) != 1:
        raise RuntimeError("请保持一个 AE 编辑窗口，并打开要补译的合成")
    host = hosts[0]
    expected_host = host_key(host)
    if expected_host is None:
        raise RuntimeError("无法确认当前 AE 的进程身份")
    with proc.Process(host["pid"], write=False) as process:
        _check_process(process, expected_host)
        profile = _capture_profile(host, data_root)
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
    effects = observed_effects(result)
    if only_effects is not None:
        effects.intersection_update(only_effects)
    terms, evidence = terms_with_options(params, snapshot, effects=effects)
    return expected_host, terms, evidence


class CompositionWatch:
    """Read confirmed additions reported by a scheduled task in the active AE editor."""

    def __init__(self, data_root, editor, effects, *, include_existing=False):
        self._root = Path(data_root)
        self._editor = editor
        self._host = host_key(editor)
        if self._host is None:
            raise RuntimeError("无法确认当前 AE 的进程身份")
        self._effects = frozenset(effects)
        self._include_existing = include_existing
        self._token = uuid.uuid4().hex
        folder = self._root / "auto-watch"
        self._lease = folder / (self._token + ".lease")
        self._output = folder / (self._token + ".json")
        self._closed = threading.Event()
        self._lock = threading.Lock()
        self._started = False
        self._renew_at = 0.0
        self._sequence = 0
        self._last_report = 0.0
        self._stalled_since = None

    def renew(self):
        now = time.monotonic()
        with self._lock:
            if self._closed.is_set() or now < self._renew_at:
                return
            self._renew_at = now + 2.0
            try:
                os.utime(self._lease, None)
            except OSError:
                # The observer stops if a lease cannot be updated. A later
                # probe reports the timeout, including during AE shutdown.
                pass

    def close(self):
        with self._lock:
            self._closed.set()
            paramnative.safe_unlink(self._lease)
            paramnative.safe_unlink(self._output)

    def _start(self, cancelled):
        pid = self._host[0]
        if not paramnative.host_has_foreground(pid):
            return False
        hwnd = proc.main_window(pid)
        with proc.Process(pid, write=False) as process:
            _check_process(process, self._host)
            profile = _capture_profile(self._editor, self._root)
            with self._lock:
                if cancelled():
                    return False
                self._lease.parent.mkdir(parents=True, exist_ok=True)
                self._lease.touch()
            result = paramnative.run_native(
                process, [], action="watchEffects", timeout=12, profile=profile,
                data_root=self._root, editor_hwnd=hwnd, cancelled=cancelled,
                watch={"token": self._token, "lease": self._lease.as_posix(),
                       "output": self._output.as_posix(), "effects": sorted(self._effects),
                       "includeExisting": self._include_existing})
        if result.get("error"):
            raise RuntimeError(str(result["error"]))
        self._started = True
        self._last_report = time.monotonic()
        return True

    def sample(self, capture_path, *, cancelled=None):
        def stopped():
            return self._closed.is_set() or (cancelled is not None and cancelled())

        empty = "connecting", [], MenuEvidence()
        if stopped() or (not self._started and not self._start(stopped)) or stopped():
            return empty
        try:
            report = json.loads(self._output.read_text(encoding="utf-8-sig"))
        except (OSError, ValueError):
            report = None  # AE may still be writing this sample.

        now = time.monotonic()
        if isinstance(report, dict) and report.get("token") == self._token:
            state, sequence, rows = (report.get(key) for key in ("state", "sequence", "parameters"))
            if (state in ("watching", "waiting", "reading") and type(sequence) is int and sequence > 0
                    and sequence >= self._sequence and isinstance(rows, list)):
                if sequence > self._sequence:
                    self._sequence = sequence
                    self._last_report = now
                    self._stalled_since = None
                if now - self._last_report < 12.0:
                    if state != "watching":
                        return state, [], MenuEvidence()
                    params = [row for row in parameter_terms(rows) if row.effect in self._effects]
                    effects = observed_effects(report) & self._effects
                    menus = menu_snapshot(capture_path, self._host) if capture_path and (params or effects) else {}
                    terms, evidence = terms_with_options(params, menus, effects=effects)
                    return state, terms, evidence
        if now - self._last_report >= 12.0:
            # AE pauses scheduled scripts during modal dialogs. Keep the
            # baseline long enough for a scheduled tick after the dialog closes.
            try:
                proc.main_window(self._host[0])
            except RuntimeError:
                self._stalled_since = now
                return "waiting", [], MenuEvidence()
            if self._stalled_since is None:
                self._stalled_since = now
            if now - self._stalled_since < 2.0:
                return "waiting", [], MenuEvidence()
            raise RuntimeError("AE 暂未返回新增效果监测结果，稍后重新连接。")
        return empty


@dataclass
class TermTranslationResult:
    accepted: list[tuple[Term, str]] = field(default_factory=list)
    pending: dict[Term, str] = field(default_factory=dict)
    message: str = ""
    blocking_status: int = 0
    service_confirmed: bool = False


def translate_terms(config, glossary, terms, cancelled, on_progress, on_translator, *, menus=None):
    """Keep same-spelling terms separate while sharing the request budget."""
    from .native_backend import selected

    terms = [row for row in terms if not keep_original(row)]
    contextual = (menus or MenuEvidence()).contextual_labels(terms)
    groups = []
    native = selected()
    model_rows = []
    occurrences = defaultdict(int)
    outcome = TermTranslationResult()
    for row in terms:
        if cancelled.is_set():
            break
        zh = contextual.get(row) or local_label(row)
        if zh is not None:
            outcome.accepted.append((row, zh))
            continue
        if native is not None:
            model_rows.append(row)
            continue
        index = occurrences[row.en]
        if index == len(groups):
            groups.append({})
        groups[index][row.en] = row
        occurrences[row.en] += 1

    if model_rows:
        indices = native.group_auto_requests([row.en for row in model_rows])
        groups = [{model_rows[i].en: model_rows[i] for i in group} for group in indices]

    total = len(terms)
    finish = len(outcome.accepted)
    if finish:
        on_progress(finish, total)
    cost = 0.0
    cache = Cache()
    service_confirmed = False

    def safe_detail(detail):
        text = detail.splitlines()[0] if detail else "翻译中断"
        if config.api_key:
            text = text.replace(config.api_key, "***")
        return text[:140]

    for group in groups:
        if cancelled.is_set():
            break
        if cost >= config.budget_usd:
            outcome.message = "达到翻译预算上限"
            break
        translator = Translator(replace(config, budget_usd=config.budget_usd - cost),
                                cache=cache, glossary=glossary)
        on_translator(translator)
        if cancelled.is_set():
            translator.cancel()
            break
        contexts = {en: {"kind": row.kind, "effect": row.effect, "parameter": row.parameter}
                    for en, row in group.items()}
        stop = False
        try:
            result = translator.translate(group, contexts=contexts,
                                          on_progress=lambda p: on_progress(finish + p.done, total))
        except (BudgetExceeded, Cancelled) as exc:
            result = exc.result
            outcome.message = "达到翻译预算上限" if isinstance(exc, BudgetExceeded) else "补译已取消"
            stop = True
        except Exception as exc:
            outcome.message = safe_detail(str(exc))
            break
        if result is not None:
            finish += result.progress.done
            cost += result.progress.cost_usd
            service_confirmed = service_confirmed or result.service_confirmed
            issue = safe_detail(result.errors[0]) if result.errors else ""
            if result.blocking_status:
                outcome.blocking_status = result.blocking_status
                outcome.message = (safe_detail(result.progress.message) if result.progress.message
                                   else issue or "翻译服务暂时无法接收请求")
                stop = True
            elif not outcome.message:
                outcome.message = issue
            for en, reason in result.pending.items():
                if en in group:
                    outcome.pending[group[en]] = safe_detail(reason)
            for report in result.reports:
                for entry in report.entries:
                    row = group.get(entry.en)
                    if row is None:
                        continue
                    zh = (entry.used_zh or entry.zh).strip()
                    if (entry.accepted and _CJK.search(zh) and len(zh) <= 120
                            and not any(ch in zh for ch in "|\x1f\x00\n\r")):
                        outcome.accepted.append((row, zh))
                    elif entry.reason:
                        outcome.pending.setdefault(row, safe_detail(entry.reason))
        if stop:
            break
    saved = {row for row, _ in outcome.accepted}
    for row in terms:
        if row in saved:
            outcome.pending.pop(row, None)
        else:
            outcome.pending.setdefault(row, outcome.message or "未取得可保存的译文")
    outcome.service_confirmed = service_confirmed and not outcome.message and not cancelled.is_set()
    return outcome
