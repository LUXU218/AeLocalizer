use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry};

use aelocalizer_core::inventory::{Inventory, NameOrigin, Plugin, PluginGroup};
use aelocalizer_dictionary::{DictStore, Resolution};
use encoding_rs::GBK;
use serde::Serialize;
use serde_json::{Value, json};

pub(crate) struct BatchWrite<'a> {
    pub entries: Vec<(&'a str, &'a str)>,
    pub skipped: usize,
    pub unknown: usize,
    pub preview: Value,
}

pub(crate) fn batch_write<'a>(
    left: &'a str,
    right: &'a str,
    known: &BTreeSet<&'a str>,
) -> BatchWrite<'a> {
    let left: Vec<_> = left
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut prefixes: Vec<_> = known.iter().copied().collect();
    prefixes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let mut pairs = Vec::new();
    let mut ordered = Vec::new();
    let mut unknown = 0;
    for line in right.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some((en, zh)) = line.split_once('\t') {
            pairs.push((en.trim(), zh.trim()));
        } else if !contains_cjk(line) {
            unknown += 1;
        } else if let Some(pair) = explicit_pair(line, known).or_else(|| {
            prefixes.iter().find_map(|name| {
                let zh = line.strip_prefix(name)?.trim_matches(|character: char| {
                    character.is_whitespace() || "：:＝=·-—".contains(character)
                });
                contains_cjk(zh).then_some((*name, zh))
            })
        }) {
            pairs.push(pair);
        } else {
            ordered.push(line);
        }
    }
    let skipped = ordered.len().saturating_sub(left.len());
    let preview = json!({
        "left": left.len(),
        "pairs": pairs.len(),
        "pairsUnknown": pairs.iter().filter(|(en, _)| !known.contains(en)).count(),
        "zhMapped": ordered.len().min(left.len()),
        "zhSkipped": skipped,
        "unknown": unknown,
    });
    pairs.extend(left.into_iter().zip(ordered));
    BatchWrite {
        entries: pairs,
        skipped,
        unknown,
        preview,
    }
}

fn explicit_pair<'a>(line: &'a str, known: &BTreeSet<&str>) -> Option<(&'a str, &'a str)> {
    [" = ", "＝", "：", ": "].into_iter().find_map(|separator| {
        let (en, zh) = line.split_once(separator)?;
        let en = en.trim();
        let zh = zh.trim();
        (!en.is_empty()
            && !contains_cjk(en)
            && contains_cjk(zh)
            && (known.is_empty() || known.contains(en)))
        .then_some((en, zh))
    })
}

fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NameRow {
    pub en: String,
    pub zh: String,
    pub slot: usize,
    pub file: String,
    pub path: String,
    pub vendor: String,
    pub suite: String,
    pub match_name: String,
    pub locked: bool,
    pub extra_files: usize,
    pub name_verified: bool,
    pub status: &'static str,
    pub status_text: &'static str,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct NameStats {
    pub total: usize,
    pub ok: usize,
    pub empty: usize,
    pub long: usize,
    pub same: usize,
}

impl NameStats {
    pub fn summary(&self) -> String {
        format!(
            "{} 个效果名 · 已译 {} · 未译 {} · 超长 {}",
            self.total,
            self.ok + self.same,
            self.empty,
            self.long
        )
    }
}

pub(crate) struct Lookup<'a> {
    resolved: &'a BTreeMap<String, Resolution>,
    aliases: HashMap<String, Option<String>>,
}

impl<'a> Lookup<'a> {
    pub fn new(resolved: &'a BTreeMap<String, Resolution>) -> Self {
        let mut aliases: HashMap<String, Option<String>> = HashMap::new();
        for key in resolved.keys() {
            let normalized = key.trim().to_lowercase();
            if normalized.is_empty() {
                continue;
            }
            match aliases.entry(normalized) {
                Entry::Vacant(entry) => {
                    entry.insert(Some(key.clone()));
                }
                Entry::Occupied(mut entry) => {
                    entry.insert(None);
                }
            }
        }
        Self { resolved, aliases }
    }

    pub fn source_key(&self, name: &str) -> Option<String> {
        if self.resolved.contains_key(name) {
            return Some(name.to_owned());
        }
        self.aliases
            .get(&name.trim().to_lowercase())
            .cloned()
            .flatten()
    }

    pub fn get(&self, name: &str) -> Option<&Resolution> {
        self.source_key(name)
            .and_then(|key| self.resolved.get(&key))
    }
}

pub(crate) fn packaged_effect_names(
    store: &DictStore,
) -> Result<BTreeMap<String, String>, serde_json::Error> {
    if !store.include_packaged_effect_names() {
        return Ok(BTreeMap::new());
    }
    let existing: BTreeSet<_> = store
        .resolve()
        .iter()
        .filter(|(_, resolution)| !resolution.zh.is_empty())
        .map(|(key, _)| key.trim().to_lowercase())
        .collect();
    Ok(builtin_effect_names()?
        .iter()
        .filter(|(en, _)| !existing.contains(&en.trim().to_lowercase()))
        .map(|(en, zh)| (en.clone(), zh.clone()))
        .collect())
}

fn builtin_effect_names() -> Result<&'static BTreeMap<String, String>, serde_json::Error> {
    static CONTENT: std::sync::OnceLock<BTreeMap<String, String>> = std::sync::OnceLock::new();
    if let Some(names) = CONTENT.get() {
        return Ok(names);
    }
    let packaged: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../../../../data/effect_names.json"))?;
    let mut names = BTreeMap::new();
    for (en, zh) in packaged {
        names
            .entry(sapphire_prefix(en))
            .or_insert_with(|| sapphire_prefix(zh));
    }
    Ok(CONTENT.get_or_init(|| names))
}

fn sapphire_prefix(text: String) -> String {
    if text.starts_with("S_") {
        text
    } else {
        format!("S_{text}")
    }
}

pub(crate) fn editor_rows(
    inventory: &Inventory,
    store: &DictStore,
) -> Result<Vec<NameRow>, serde_json::Error> {
    Ok(collect_rows(
        inventory,
        store.resolve(),
        &packaged_effect_names(store)?,
        None,
        false,
    ))
}

pub fn collect_rows(
    inventory: &Inventory,
    resolved: &BTreeMap<String, Resolution>,
    packaged: &BTreeMap<String, String>,
    groups: Option<&[String]>,
    verified_only: bool,
) -> Vec<NameRow> {
    let lookup = Lookup::new(resolved);
    let packaged: BTreeMap<_, _> = packaged
        .iter()
        .map(|(en, zh)| (en.trim().to_lowercase(), zh))
        .collect();
    let mut buckets: BTreeMap<String, Vec<(&PluginGroup, &Plugin)>> = BTreeMap::new();
    for group in inventory
        .groups
        .iter()
        .filter(|group| groups.is_none_or(|ids| ids.iter().any(|id| id == &group.id)))
    {
        for file in &group.files {
            let en = file.display_name.trim();
            if en.is_empty() {
                continue;
            }
            buckets
                .entry(en.to_owned())
                .or_default()
                .push((group, file));
        }
    }

    let mut rows = Vec::with_capacity(buckets.len());
    for (en, items) in buckets {
        let verified: Vec<_> = items
            .iter()
            .filter(|(_, file)| file.name_origin == NameOrigin::Pipl)
            .copied()
            .collect();
        if verified.is_empty() && verified_only {
            continue;
        }
        let (group, file) = verified.first().copied().unwrap_or(items[0]);
        let slot = verified
            .iter()
            .filter_map(|(_, file)| file.name_capacity)
            .filter(|length| *length > 0)
            .min()
            .unwrap_or(0);
        let resolution = lookup.get(&en).filter(|row| !row.zh.is_empty());
        let zh = resolution
            .map(|row| &row.zh)
            .or_else(|| packaged.get(&en.trim().to_lowercase()).copied())
            .cloned()
            .unwrap_or_default();
        let status = status_of(&en, &zh, slot);
        rows.push(NameRow {
            en,
            zh,
            slot,
            file: file.file_name.clone(),
            path: file.path.to_string_lossy().into_owned(),
            vendor: if group.vendor.is_empty() {
                group.label.clone()
            } else {
                group.vendor.clone()
            },
            suite: suite_of(group),
            match_name: file.match_name.clone(),
            locked: resolution.is_some_and(|row| row.locked),
            extra_files: items.len() - 1,
            name_verified: !verified.is_empty(),
            status,
            status_text: status_text(status),
        });
    }
    rows.sort_by_cached_key(|row| {
        (
            row.vendor.to_lowercase(),
            row.suite.to_lowercase(),
            row.en.to_lowercase(),
        )
    });
    rows
}

pub(crate) fn suite_of(group: &PluginGroup) -> String {
    if group.builtin_adobe() {
        return "Adobe 内置".into();
    }
    if group.vendor == "Sapphire" {
        return "Sapphire".into();
    }
    let label = strip_count_suffix(&group.label);
    if !label.is_empty() {
        label
    } else if !group.vendor.is_empty() {
        group.vendor.clone()
    } else {
        "未分组".into()
    }
}

fn strip_count_suffix(label: &str) -> String {
    let label = label.trim();
    let Some(start) = label.rfind('(') else {
        return label.into();
    };
    let tail = label[start..].trim();
    if tail.starts_with('(') && tail.ends_with(')') && tail[1..tail.len() - 1].contains("个效果")
    {
        label[..start].trim().to_owned()
    } else {
        label.into()
    }
}

pub fn status_of(en: &str, zh: &str, slot: usize) -> &'static str {
    let zh = zh.trim();
    if zh.is_empty() {
        "empty"
    } else if zh == en.trim() {
        "same"
    } else if slot > 0 && gbk_len(zh) > slot {
        "long"
    } else {
        "ok"
    }
}

fn status_text(status: &str) -> &'static str {
    match status {
        "ok" => "正常",
        "empty" => "未翻译",
        "long" => "超长",
        "same" => "同英文",
        _ => "",
    }
}

fn gbk_len(text: &str) -> usize {
    let (encoded, _, had_errors) = GBK.encode(text);
    if had_errors {
        usize::MAX
    } else {
        encoded.len()
    }
}

pub fn stats(rows: &[NameRow]) -> NameStats {
    let mut stats = NameStats::default();
    for row in rows {
        match row.status {
            "ok" => stats.ok += 1,
            "empty" => stats.empty += 1,
            "long" => stats.long += 1,
            "same" => stats.same += 1,
            _ => {}
        }
    }
    stats.total = rows.len();
    stats
}

pub fn filter<'a>(
    rows: &'a [NameRow],
    query: &str,
    only_zh: bool,
    vendor: &str,
) -> Vec<&'a NameRow> {
    let query = query.trim().to_lowercase();
    rows.iter()
        .filter(|row| {
            (query.is_empty()
                || row.en.to_lowercase().contains(&query)
                || row.zh.to_lowercase().contains(&query))
                && (!only_zh || row.zh.chars().any(is_cjk))
                && (vendor.is_empty() || row.vendor == vendor)
        })
        .collect()
}

fn is_cjk(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

pub fn vendors(rows: &[NameRow]) -> Vec<Value> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        *counts.entry(row.vendor.as_str()).or_default() += 1;
    }
    let mut list: Vec<_> = counts.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    list.into_iter()
        .map(|(value, count)| json!({ "value": value, "count": count }))
        .collect()
}

pub fn suite_counts(rows: &[&NameRow]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in rows {
        *counts.entry(row.suite.clone()).or_default() += 1;
    }
    counts
}

pub fn find<'a>(rows: &'a [NameRow], key: &str) -> Option<&'a NameRow> {
    let key = key.trim();
    rows.iter()
        .find(|row| row.en == key || row.en.trim().eq_ignore_ascii_case(key))
}
