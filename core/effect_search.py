"""Rank the active AE effect catalog with inventory and dictionary metadata."""
from bisect import bisect_right
from collections import Counter, defaultdict
from collections.abc import Sequence
from dataclasses import dataclass, replace
from functools import lru_cache
from operator import index
import os
import re
import sys
import unicodedata

from ._rust_core import SearchIndex
from .effects import resolve_effect_name
from .nameeditor import EffectNameLookup, suite_of


_HAN = re.compile(r"[\u3400-\u9fff]")
_PREFIX = re.compile(r"^(S_|BCC\+\s*|BCC[_ ]+|CC\s+|Trapcode\s+|uni\.\s*|RG\s+)", re.I)
_ADOBE_PREFIX = re.compile(r"^ADBE\s+", re.I)
_LEGACY_SUFFIX = re.compile(r"(?:\s*[(（]\s*(?:legacy|obsolete|旧版|已过时)\s*[)）]|"
                            r"\s+(?:legacy|obsolete)|\s*旧版)$", re.I)
_LEGACY = "旧版"
_CURRENT = "新版"
# Adobe releases can expose both Median IDs with the same localized caption.
_ADOBE_LEGACY_MATCHES = {"ADBE Median"}
_ADOBE_ENGLISH_TITLES = {"ADBE PS Median": "Median"}
_WORDS = re.compile(r"[a-z0-9+]+|[\u3400-\u9fff]+", re.I)
_PINYIN_INITIALS = "abcdefghjklmnopqrstwxyz"
# In GB2312 level 1, characters are ordered by the primary Mandarin reading.
_PINYIN_STARTS = (
    0xB0A1, 0xB0C5, 0xB2C1, 0xB4EE, 0xB6EA, 0xB7A2, 0xB8C1, 0xB9FE,
    0xBBF7, 0xBFA6, 0xC0AC, 0xC2E8, 0xC4C3, 0xC5B6, 0xC5BE, 0xC6DA,
    0xC8BB, 0xC8F6, 0xCBFA, 0xCDDA, 0xCEF4, 0xD1B9, 0xD4D1,
)


@lru_cache(maxsize=4096)
def _initial(char):
    try:
        encoded = char.encode("gb2312")
    except UnicodeEncodeError:
        pass
    else:
        code = int.from_bytes(encoded, "big")
        if 0xB0A1 <= code <= 0xD7F9:
            return _PINYIN_INITIALS[bisect_right(_PINYIN_STARTS, code) - 1]
    if os.name == "nt":
        compare = _pinyin_compare()
        for code, letter in reversed(tuple(zip(_PINYIN_STARTS, _PINYIN_INITIALS))):
            boundary = code.to_bytes(2, "big").decode("gb2312")
            result = compare("zh-CN", 0, char, 1, boundary, 1, None, None, None)
            if result in (2, 3):
                return letter
    return ""


@lru_cache(maxsize=1)
def _pinyin_compare():
    """Use Windows pinyin ordering for characters outside GB2312 level 1."""
    from ctypes import WinDLL, c_int, c_ulong, c_void_p, c_wchar_p

    compare = WinDLL("kernel32").CompareStringEx
    compare.argtypes = (c_wchar_p, c_ulong, c_wchar_p, c_int, c_wchar_p, c_int,
                        c_void_p, c_void_p, c_void_p)
    return compare


def _normalized(value):
    return unicodedata.normalize("NFKC", value).casefold()


def _full_name_key(value):
    return " ".join(_normalized(value).split())


def _compact(value):
    return "".join(_WORDS.findall(_normalized(value)))


def _camel_initials(value):
    split = re.sub(r"([A-Z])([A-Z][a-z])", r"\1 \2", value)
    split = re.sub(r"([a-z0-9])([A-Z])", r"\1 \2", split)
    return "".join(word[0].lower() for word in re.findall(r"[A-Za-z0-9]+", split))


def _prefix_and_body(value):
    match = _PREFIX.match(value)
    return (match[0], value[match.end():].strip()) if match else ("", value)


def _name_family(value):
    prefix, _ = _prefix_and_body(value.strip())
    family = prefix.strip().casefold()
    return "bcc" if family.startswith("bcc") else family


def _display_title(value):
    return _ADOBE_PREFIX.sub("", value.strip())


def _without_legacy_suffix(value):
    return _LEGACY_SUFFIX.sub("", value).strip() or value


def _obsolete_category(category):
    key = category.strip().casefold()
    return key in {"_obsolete", "obsolete", "旧版", "已过时", "过时"} or key.endswith(" obsolete")


def _fallback_english_name(match, display, catalog):
    if match in _ADOBE_ENGLISH_TITLES:
        return _ADOBE_ENGLISH_TITLES[match]
    # Adobe sometimes registers a newer internal ID for the same visible name.
    if _ADOBE_PREFIX.match(match):
        base = match.rstrip("0123456789").rstrip()
        if base != match and base in catalog and catalog[base][0] == display:
            return _display_title(base)
    return match


def chinese_title(original, translated):
    if not translated or not _HAN.search(translated):
        return ""
    prefix, _ = _prefix_and_body(original)
    if not prefix:
        return translated.strip()
    body = translated.strip()
    while _PREFIX.match(body):
        _, body = _prefix_and_body(body)
    return prefix + body


def _vendor_and_suite(display, match):
    family = _name_family(display) or _name_family(match)
    if family == "s_":
        return "Boris FX", "Sapphire"
    if family == "bcc":
        return "Boris FX", "Continuum"
    if family == "cc":
        return "Cycore", "CycoreFX"
    if family == "trapcode":
        return "Maxon / Red Giant", "Trapcode"
    if family == "uni.":
        return "Maxon / Red Giant", "Universe"
    if _ADOBE_PREFIX.match(match):
        return "Adobe", "Adobe 内置"
    return "", ""


def inventory_metadata(inventory):
    by_match = defaultdict(list)
    for group in getattr(inventory, "groups", ()):
        for plugin in group.files:
            if plugin.match_name:
                by_match[plugin.match_name].append(
                    (plugin.display_name or "", group.vendor, suite_of(group), group.selected)
                )
    return by_match


@dataclass(frozen=True)
class Effect:
    match: str
    english: str
    chinese: str
    detail: str
    category: str
    selected: bool
    full_names: frozenset[str]
    names: tuple
    abbreviations: tuple
    metadata: tuple
    version_label: str = ""


def index_catalog(catalog, inventory, translations):
    lookup = EffectNameLookup(translations)
    names_for_translation = defaultdict(set)
    for original, translated in translations.items():
        if _HAN.search(translated):
            _, body = _prefix_and_body(_display_title(translated))
            family = _name_family(original) or _name_family(translated)
            names_for_translation[family, body].add(original)

    unique = {}
    for entry in catalog:
        if not isinstance(entry, dict):
            continue
        match, display, category = (entry.get(key, "") for key in ("matchName", "displayName", "category"))
        if not all(isinstance(value, str) and value for value in (match, display, category)) or match in unique:
            continue
        unique[match] = (display.strip(), category)

    effects = []
    versions = {}
    same_native_title = defaultdict(list)
    for match, (display, category) in unique.items():
        owners = inventory.get(match, ())
        display_title = _display_title(display)
        native_title = _without_legacy_suffix(display_title)
        obsolete = _obsolete_category(category)
        legacy = obsolete or native_title != display_title or match in _ADOBE_LEGACY_MATCHES
        if legacy:
            versions[match] = _LEGACY
        original = display
        if _HAN.search(display):
            original = next((row[0] for row in owners if row[0] and not _HAN.search(row[0])), "")
            if not original:
                prefix, body = _prefix_and_body(native_title)
                family = _name_family(display) or _name_family(match)
                # The same Chinese body can describe both a built-in and a plug-in.
                originals = names_for_translation.get((family, body)) or names_for_translation.get(("", body), ())
                if match in originals or len(originals) == 1:
                    original = match if match in originals else next(iter(originals))
                    if prefix and not _prefix_and_body(original)[0]:
                        original = prefix + original
                else:
                    original = _fallback_english_name(match, display, unique)
        inferred_vendor, inferred_suite = _vendor_and_suite(display, match)
        vendor = next((row[1] for row in owners if row[1] and row[1] != "其它第三方"), inferred_vendor)
        suite = next((row[2] for row in owners if row[2]), inferred_suite)
        if vendor and suite:
            same_native_title[vendor, suite, _full_name_key(native_title)].append(match)
        original_key = original
        original = _display_title(original)
        if legacy:
            original = _without_legacy_suffix(original)
        prefix, body = _prefix_and_body(original)
        exact = translations.get(original_key) or translations.get(original) or translations.get(match)
        translated = (exact or lookup.get(original_key) or lookup.get(original) or lookup.get(match)
                      or resolve_effect_name(original, match, translations) or translations.get(body))
        if vendor == "Adobe" and translated and _name_family(translated):
            translated = None
        translated = _display_title(chinese_title(original, translated or (display if _HAN.search(display) else "")))
        translated_key = translated
        if legacy:
            translated = _without_legacy_suffix(translated)
        category_title = "" if obsolete else category
        detail = " · ".join(dict.fromkeys(filter(None, (vendor, suite, category_title))))
        full_names = frozenset(_full_name_key(title) for title in
                               (original, translated, translated_key, display, native_title, match) if title)
        names = tuple(dict.fromkeys(map(_compact, (original, body, translated, display, match))))
        pinyin = "".join(_initial(char) or " " for char in (translated or display) if _HAN.fullmatch(char)).strip()
        abbreviations = tuple(set(filter(None, (_camel_initials(original), _camel_initials(body), pinyin))))
        metadata = tuple(filter(None, map(_compact, (vendor, inferred_vendor, suite, inferred_suite, category, prefix))))
        effects.append(Effect(match, original, translated, detail, category, any(row[3] for row in owners),
                              full_names, names, abbreviations, metadata))

    # Label the current version when the suite has one non-legacy entry for this name.
    for matches in same_native_title.values():
        current = [match for match in matches if match not in versions]
        if len(matches) > 1 and len(current) == 1:
            versions[current[0]] = _CURRENT

    duplicates = Counter((effect.english.casefold(), effect.chinese, effect.detail, versions.get(effect.match, ""))
                         for effect in effects)
    results = []
    for effect in effects:
        version = versions.get(effect.match, "")
        detail = effect.detail
        if duplicates[(effect.english.casefold(), effect.chinese, detail, version)] > 1:
            detail = " · ".join(filter(None, (detail, _display_title(effect.match))))
        aliases = set()
        if version:
            labels = (version, "Legacy", "Obsolete") if version == _LEGACY else (version,)
            native_title = _without_legacy_suffix(_display_title(unique[effect.match][0]))
            aliases = {_full_name_key(alias)
                       for title in filter(None, (effect.english, effect.chinese, native_title))
                       for label in labels for alias in (f"{title} {label}", f"{title} ({label})")}
        results.append(replace(effect, detail=detail, version_label=version, full_names=effect.full_names | aliases))
    return results


def _search_bytes(text: str) -> bytes:
    # Preserve Unicode key ordering and any unpaired surrogates in catalog data.
    return text.encode("utf-8", errors="surrogatepass")


class EffectSearchIndex(Sequence[Effect]):
    """Keep one Rust index per catalog while the filter and query change."""

    _ORIGIN_LABELS = {"": "", "favorite": "收藏", "recent": "最近使用"}

    def __init__(self, effects):
        self._effects = tuple(effects)
        self._index = SearchIndex([
            (_search_bytes(effect.match), _search_bytes(effect.english.casefold()),
             effect.selected, effect.version_label == _LEGACY,
             list(map(_search_bytes, effect.full_names)), list(map(_search_bytes, effect.names)),
             list(map(_search_bytes, effect.abbreviations)), list(map(_search_bytes, effect.metadata)))
            for effect in self._effects
        ])

    def __len__(self):
        return len(self._effects)

    def __getitem__(self, index):
        return self._effects[index]

    def find(self, query, selected_only, favorites, recent, limit, *, favorites_only):
        text = _full_name_key(query)
        if limit is not None:
            limit = max(-sys.maxsize - 1, min(index(limit), sys.maxsize))
        rows = self._index.find((
            _search_bytes(text), list(map(_search_bytes, _WORDS.findall(text))),
            bool(selected_only), bool(favorites_only),
            [_search_bytes(key) for key in favorites if isinstance(key, str)],
            [_search_bytes(key) for key in recent if isinstance(key, str)],
            limit,
        ))
        return [(self._effects[row], self._ORIGIN_LABELS[origin]) for row, origin in rows]


def find_effects(effects, query, selected_only, favorites, recent, limit=100, *, favorites_only=False):
    catalog = effects if isinstance(effects, EffectSearchIndex) else EffectSearchIndex(effects)
    return catalog.find(query, selected_only, favorites, recent, limit, favorites_only=favorites_only)
