use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::LazyLock,
};

use aelocalizer_core::{
    effect_search::{Effect, SearchIndex},
    inventory::{Inventory, Plugin, PluginGroup},
};
use aelocalizer_dictionary::Resolution;
use encoding_rs::GBK;
use regex::Regex;
use serde_json::Value;

use crate::names::{Lookup, suite_of};

use super::Row;

static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(S_|BCC\+\s*|BCC[_ ]+|CC\s+|Trapcode\s+|uni\.\s*|RG\s+)").unwrap()
});
static ADOBE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^ADBE\s+").unwrap());
static LEGACY_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\s*[(（]\s*(?:legacy|obsolete|旧版|已过时)\s*[)）]|\s+(?:legacy|obsolete)|\s*旧版)$").unwrap()
});
static WORDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-z0-9+]+|[\u{3400}-\u{9fff}]+").unwrap());
static CAMEL_ACRONYM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Z])([A-Z][a-z])").unwrap());
static CAMEL_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());
static ENGLISH_WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-zA-Z0-9]+").unwrap());

const OLD: &str = "旧版";
const NEW: &str = "新版";
const PINYIN_INITIALS: &[u8] = b"abcdefghjklmnopqrstwxyz";
const PINYIN_STARTS: [u16; 23] = [
    0xB0A1, 0xB0C5, 0xB2C1, 0xB4EE, 0xB6EA, 0xB7A2, 0xB8C1, 0xB9FE, 0xBBF7, 0xBFA6, 0xC0AC, 0xC2E8,
    0xC4C3, 0xC5B6, 0xC5BE, 0xC6DA, 0xC8BB, 0xC8F6, 0xCBFA, 0xCDDA, 0xCEF4, 0xD1B9, 0xD4D1,
];

fn han(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}

pub(super) fn fold(text: &str) -> String {
    text.to_lowercase().replace('ß', "ss").replace('ς', "σ")
}

#[cfg(windows)]
fn compatibility(text: &str) -> String {
    use std::ptr::null_mut;
    use windows_sys::Win32::Globalization::{NormalizationKC, NormalizeString};
    if text.is_ascii() {
        return text.to_owned();
    }

    let units: Vec<_> = text.encode_utf16().collect();
    let size = unsafe {
        NormalizeString(
            NormalizationKC,
            units.as_ptr(),
            units.len() as i32,
            null_mut(),
            0,
        )
    };
    if size > 0 {
        let mut output = vec![0; size as usize];
        let written = unsafe {
            NormalizeString(
                NormalizationKC,
                units.as_ptr(),
                units.len() as i32,
                output.as_mut_ptr(),
                size,
            )
        };
        if written > 0 {
            return String::from_utf16_lossy(&output[..written as usize]);
        }
    }
    text.to_owned()
}

#[cfg(not(windows))]
fn compatibility(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{3000}' => ' ',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            _ => ch,
        })
        .collect()
}

pub(super) fn full_key(text: &str) -> String {
    fold(&compatibility(text))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn tokens(key: &str) -> Vec<Vec<u8>> {
    WORDS
        .find_iter(key)
        .map(|word| word.as_str().as_bytes().to_vec())
        .collect()
}

fn compact(text: &str) -> Vec<u8> {
    tokens(&full_key(text)).concat()
}

fn camel_initials(text: &str) -> Vec<u8> {
    let acronyms = CAMEL_ACRONYM.replace_all(text, "$1 $2");
    let split = CAMEL_BOUNDARY.replace_all(&acronyms, "$1 $2");
    ENGLISH_WORDS
        .find_iter(&split)
        .map(|word| word.as_str().as_bytes()[0].to_ascii_lowercase())
        .collect()
}

fn pinyin_initial(ch: char) -> char {
    let mut buffer = [0; 4];
    let (bytes, _, _) = GBK.encode(ch.encode_utf8(&mut buffer));
    if let [hi, lo] = bytes.as_ref() {
        let code = u16::from_be_bytes([*hi, *lo]);
        if (0xB0A1..=0xD7F9).contains(&code) && (0xA1..=0xFE).contains(lo) {
            return PINYIN_INITIALS[PINYIN_STARTS.partition_point(|start| *start <= code) - 1]
                .into();
        }
    }
    windows_pinyin_initial(ch).unwrap_or(' ')
}

#[cfg(windows)]
fn windows_pinyin_initial(ch: char) -> Option<char> {
    use std::ptr::null;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_GREATER_THAN, CompareStringEx};

    static BOUNDARIES: LazyLock<Vec<u16>> = LazyLock::new(|| {
        PINYIN_STARTS
            .iter()
            .filter_map(|code| {
                let bytes = code.to_be_bytes();
                GBK.decode_without_bom_handling_and_without_replacement(&bytes)?
                    .encode_utf16()
                    .next()
            })
            .collect()
    });
    let mut buffer = [0; 2];
    let encoded = ch.encode_utf16(&mut buffer);
    BOUNDARIES
        .iter()
        .zip(PINYIN_INITIALS)
        .rev()
        .find_map(|(boundary, letter)| {
            let order = unsafe {
                CompareStringEx(
                    windows_sys::w!("zh-CN"),
                    0,
                    encoded.as_ptr(),
                    encoded.len() as i32,
                    boundary,
                    1,
                    null(),
                    null(),
                    0,
                )
            };
            matches!(order, CSTR_EQUAL | CSTR_GREATER_THAN).then_some(char::from(*letter))
        })
}

#[cfg(not(windows))]
fn windows_pinyin_initial(_: char) -> Option<char> {
    None
}

fn prefix(text: &str) -> (&str, &str) {
    PREFIX.find(text).map_or(("", text), |matched| {
        (matched.as_str(), text[matched.end()..].trim())
    })
}

fn family(text: &str) -> String {
    let name = prefix(text.trim()).0.trim().to_ascii_lowercase();
    if name.starts_with("bcc") {
        "bcc".into()
    } else {
        name
    }
}

fn title(text: &str) -> &str {
    let text = text.trim();
    ADOBE
        .find(text)
        .map_or(text, |matched| &text[matched.end()..])
}

fn without_legacy(text: &str) -> &str {
    LEGACY_SUFFIX
        .find(text)
        .map_or(text, |matched| text[..matched.start()].trim())
}

fn obsolete(category: &str) -> bool {
    let key = fold(category.trim());
    matches!(
        key.as_str(),
        "_obsolete" | "obsolete" | "旧版" | "已过时" | "过时"
    ) || key.ends_with(" obsolete")
}

fn infer_owner(display: &str, id: &str) -> (&'static str, &'static str) {
    let family = family(display);
    let key = if family.is_empty() {
        self::family(id)
    } else {
        family
    };
    match key.as_str() {
        "s_" => ("Boris FX", "Sapphire"),
        "bcc" => ("Boris FX", "Continuum"),
        "cc" => ("Cycore", "CycoreFX"),
        "trapcode" => ("Maxon / Red Giant", "Trapcode"),
        "uni." => ("Maxon / Red Giant", "Universe"),
        _ if ADOBE.is_match(id) => ("Adobe", "Adobe 内置"),
        _ => ("", ""),
    }
}

fn chinese_title(original: &str, translated: &str) -> String {
    if !translated.chars().any(han) {
        return String::new();
    }
    let (original_prefix, _) = prefix(original);
    if original_prefix.is_empty() {
        return translated.trim().to_owned();
    }
    let mut body = translated.trim();
    while let Some(next) = PREFIX.find(body) {
        body = body[next.end()..].trim();
    }
    format!("{original_prefix}{body}")
}

fn collect_owners(inventory: Option<&Inventory>) -> HashMap<&str, Vec<(&PluginGroup, &Plugin)>> {
    let mut owners: HashMap<_, Vec<_>> = HashMap::new();
    for group in inventory
        .into_iter()
        .flat_map(|inventory| &inventory.groups)
    {
        for plugin in &group.files {
            let ids: BTreeSet<_> = plugin
                .match_names
                .iter()
                .chain([&plugin.match_name])
                .map(String::as_str)
                .filter(|id| !id.is_empty())
                .collect();
            for id in ids {
                owners.entry(id).or_default().push((group, plugin));
            }
        }
    }
    owners
}

fn exact<'a>(
    words: &'a BTreeMap<String, Resolution>,
    builtin: &'a BTreeMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    words
        .get(key)
        .map(|word| word.zh.as_str())
        .or_else(|| builtin.get(key).map(String::as_str))
}

fn recover_english<'a>(
    id: &'a str,
    display: &'a str,
    native_title: &'a str,
    entries: &HashMap<&str, (&str, &str)>,
    owners: &[(&'a PluginGroup, &'a Plugin)],
    reverse: &HashMap<(String, &str), BTreeSet<&'a str>>,
) -> String {
    if !display.chars().any(han) {
        return display.to_owned();
    }
    if let Some(name) = owners
        .iter()
        .map(|(_, plugin)| plugin.display_name.as_str())
        .find(|name| !name.is_empty() && !name.chars().any(han))
    {
        return name.to_owned();
    }
    let (display_prefix, body) = prefix(native_title);
    let family = family(display);
    let family = if family.is_empty() {
        self::family(id)
    } else {
        family
    };
    if let Some(originals) = reverse
        .get(&(family, body))
        .or_else(|| reverse.get(&(String::new(), body)))
    {
        let original = if originals.contains(id) {
            Some(id)
        } else if originals.len() == 1 {
            originals.first().copied()
        } else {
            None
        };
        if let Some(original) = original {
            return if !display_prefix.is_empty() && prefix(original).0.is_empty() {
                format!("{display_prefix}{original}")
            } else {
                original.to_owned()
            };
        }
    }
    if id == "ADBE PS Median" {
        return "Median".into();
    }
    if ADOBE.is_match(id) {
        let base = id
            .trim_end_matches(|ch: char| ch.is_ascii_digit())
            .trim_end();
        if base != id && entries.get(base).is_some_and(|(name, _)| *name == display) {
            return title(base).to_owned();
        }
    }
    id.to_owned()
}

pub(super) fn index(
    catalog: &Value,
    inventory: Option<&Inventory>,
    words: &BTreeMap<String, Resolution>,
    builtin: &BTreeMap<String, String>,
) -> (Vec<Row>, SearchIndex) {
    let owners = collect_owners(inventory);
    let lookup = Lookup::new(words);
    let mut reverse = HashMap::<_, BTreeSet<_>>::new();
    for (original, translated) in words
        .iter()
        .map(|(original, word)| (original, &word.zh))
        .chain(
            builtin
                .iter()
                .filter(|(original, _)| !words.contains_key(*original)),
        )
        .filter(|(_, translation)| translation.chars().any(han))
    {
        let mut family = family(original);
        if family.is_empty() {
            family = self::family(translated);
        }
        reverse
            .entry((family, prefix(title(translated)).1))
            .or_default()
            .insert(original.as_str());
    }

    let mut entries = HashMap::new();
    let mut catalog_order = Vec::new();
    for entry in catalog.as_array().into_iter().flatten() {
        let (Some(id), Some(display), Some(category)) = (
            entry["matchName"].as_str().filter(|id| !id.is_empty()),
            entry["displayName"]
                .as_str()
                .filter(|title| !title.is_empty()),
            entry["category"]
                .as_str()
                .filter(|category| !category.is_empty()),
        ) else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(item) = entries.entry(id) {
            item.insert((display.trim(), category));
            catalog_order.push(id);
        }
    }

    let mut rows = Vec::new();
    let mut effects = Vec::new();
    let mut native_titles: HashMap<_, Vec<_>> = HashMap::new();
    let mut initials = HashMap::new();
    for id in catalog_order {
        let (display, category) = entries[id];
        let owners = owners.get(id).map_or(&[][..], Vec::as_slice);
        let display_title = title(display);
        let native_title = without_legacy(display_title);
        let obsolete = obsolete(category);
        let legacy = obsolete || native_title != display_title || id == "ADBE Median";
        let original_key = recover_english(id, display, native_title, &entries, owners, &reverse);
        let (inferred_vendor, inferred_suite) = infer_owner(display, id);
        let vendor = owners
            .iter()
            .map(|(group, _)| group.vendor.as_str())
            .find(|vendor| !vendor.is_empty() && *vendor != "其它第三方")
            .unwrap_or(inferred_vendor);
        let suite = owners
            .iter()
            .map(|(group, _)| suite_of(group))
            .find(|suite| !suite.is_empty())
            .unwrap_or_else(|| inferred_suite.into());
        if !vendor.is_empty() && !suite.is_empty() {
            native_titles
                .entry((vendor, suite.clone(), full_key(native_title)))
                .or_default()
                .push(rows.len());
        }
        let original = title(&original_key);
        let original = if legacy {
            without_legacy(original)
        } else {
            original
        };
        let (original_prefix, body) = prefix(original);
        let labels = [original_key.as_str(), original, id];
        let translation = labels
            .iter()
            .find_map(|label| exact(words, builtin, label))
            .or_else(|| {
                labels
                    .iter()
                    .find_map(|label| lookup.get(label).map(|entry| entry.zh.as_str()))
            })
            .or_else(|| exact(words, builtin, body))
            .or_else(|| exact(words, builtin, prefix(title(id)).1))
            .filter(|hit| vendor != "Adobe" || family(hit).is_empty())
            .or_else(|| display.chars().any(han).then_some(display))
            .unwrap_or_default();
        let translated_key = chinese_title(original, translation);
        let translated_key = title(&translated_key);
        let translated = if legacy {
            without_legacy(translated_key)
        } else {
            translated_key
        };
        let detail = [vendor, suite.as_str(), if obsolete { "" } else { category }]
            .into_iter()
            .fold(Vec::new(), |mut pieces, entry| {
                if !entry.is_empty() && !pieces.contains(&entry) {
                    pieces.push(entry);
                }
                pieces
            })
            .join(" · ");

        let search_title = if translated.is_empty() {
            display
        } else {
            translated
        };
        let pinyin: String = search_title
            .chars()
            .filter(|ch| han(*ch))
            .map(|ch| *initials.entry(ch).or_insert_with(|| pinyin_initial(ch)))
            .collect();
        let full_names = [
            original,
            translated,
            translated_key,
            display,
            native_title,
            id,
        ]
        .into_iter()
        .filter(|name| !name.is_empty())
        .map(|name| full_key(name).into_bytes())
        .collect();
        effects.push(Effect {
            match_name: id.as_bytes().to_vec(),
            sort_name: fold(original).into_bytes(),
            selected: owners.iter().any(|(group, _)| group.selected),
            legacy,
            full_names,
            names: [original, body, translated, display, id]
                .into_iter()
                .map(compact)
                .collect(),
            abbreviations: [
                camel_initials(original),
                camel_initials(body),
                pinyin.trim().as_bytes().to_vec(),
            ]
            .into_iter()
            .filter(|entry| !entry.is_empty())
            .collect(),
            metadata: [
                vendor,
                inferred_vendor,
                &suite,
                inferred_suite,
                category,
                original_prefix,
            ]
            .into_iter()
            .map(compact)
            .filter(|entry| !entry.is_empty())
            .collect(),
        });
        rows.push(Row {
            id: id.into(),
            en: original.into(),
            zh: translated.into(),
            detail,
            version: if legacy { OLD } else { "" },
        });
    }

    for matches in native_titles.values().filter(|matches| matches.len() > 1) {
        let mut current = matches
            .iter()
            .copied()
            .filter(|index| rows[*index].version.is_empty());
        if let Some(index) = current.next().filter(|_| current.next().is_none()) {
            rows[index].version = NEW;
        }
    }
    let mut duplicates = HashMap::new();
    for row in &rows {
        *duplicates
            .entry((
                fold(&row.en),
                row.zh.clone(),
                row.detail.clone(),
                row.version,
            ))
            .or_insert(0) += 1;
    }
    for (row, effect) in rows.iter_mut().zip(&mut effects) {
        if duplicates[&(
            fold(&row.en),
            row.zh.clone(),
            row.detail.clone(),
            row.version,
        )] > 1
        {
            row.detail = [row.detail.as_str(), title(&row.id)]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
        }
        let versions: &[&str] = match row.version {
            OLD => &[OLD, "Legacy", "Obsolete"],
            NEW => &[NEW],
            _ => &[],
        };
        let native_title = without_legacy(title(entries[row.id.as_str()].0));
        for title in [row.en.as_str(), row.zh.as_str(), native_title]
            .into_iter()
            .filter(|title| !title.is_empty())
        {
            for suffix in versions {
                effect.full_names.extend([
                    full_key(&format!("{title} {suffix}")).into_bytes(),
                    full_key(&format!("{title} ({suffix})")).into_bytes(),
                ]);
            }
        }
    }
    (rows, SearchIndex::new(effects))
}

#[cfg(test)]
#[test]
fn catalog_matches_official_picker_titles_filters_and_ranking() {
    use aelocalizer_core::effect_search::{Origin, Query};
    use serde_json::json;

    let entries = json!([
        {"matchName":"S_GlowRainbow","displayName":"S_GlowRainbow","category":"Sapphire Lighting"},
        {"matchName":"BCC_AMBIENT","displayName":"BCC+ Ambient Light","category":"Lighting"},
        {"matchName":"BCC_AMBIENT_TRANS","displayName":"BCC+ Ambient Light","category":"Lighting"},
        {"matchName":"ADBE Median","displayName":"中间值（旧版）","category":"杂色和颗粒"},
        {"matchName":"ADBE PS Median","displayName":"中间值","category":"杂色和颗粒"},
        {"matchName":"Render","displayName":"Render","category":"Tools"}
    ]);
    let names = BTreeMap::from([
        ("S_GlowRainbow".into(), "S_S_彩虹辉光".into()),
        ("BCC+ Ambient Light".into(), "BCC 环境光".into()),
        ("Median".into(), "中值".into()),
        ("Render".into(), "渲染".into()),
    ]);
    let (rows, index) = index(&entries, None, &BTreeMap::new(), &names);
    let ids = |query: &str, selected_only: bool| {
        let key = full_key(query);
        index
            .find(Query {
                full_name: key.as_bytes(),
                tokens: &tokens(&key),
                selected_only,
                ..Default::default()
            })
            .into_iter()
            .map(|(index, source)| {
                assert_eq!(source, Origin::Search);
                rows[index].id.as_str()
            })
            .collect::<Vec<_>>()
    };
    for query in [
        "彩虹辉光",
        "chhg",
        "glow rainbow",
        "gr",
        "sapphire 辉光",
        "boris 彩虹",
        "Ｓ＿ＧｌｏｗＲａｉｎｂｏｗ",
    ] {
        assert_eq!(ids(query, false), ["S_GlowRainbow"], "{query}");
    }
    assert_eq!(rows[0].zh, "S_彩虹辉光");
    assert_eq!(
        ids("continuum 环境", false),
        ["BCC_AMBIENT", "BCC_AMBIENT_TRANS"]
    );
    assert!(ids("continuum 环境", true).is_empty());
    assert!(rows[1].detail.ends_with("BCC_AMBIENT"));
    assert!(rows[2].detail.ends_with("BCC_AMBIENT_TRANS"));
    assert_eq!(ids("中间值", false), ["ADBE PS Median", "ADBE Median"]);
    assert_eq!(ids("中间值（旧版）", false), ["ADBE Median"]);
    assert_eq!(ids("中间值 新版", false), ["ADBE PS Median"]);
    assert_eq!(ids("Median (Legacy)", false), ["ADBE Median"]);
    assert_eq!((rows[3].version, rows[4].version), (OLD, NEW));
    #[cfg(windows)]
    assert_eq!(ids("xr", false), ["Render"]);
}
