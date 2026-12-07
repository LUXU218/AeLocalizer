use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use aelocalizer_dictionary::{AutoKind, AutoRow, DictStore, LayerEntries};
use aelocalizer_engine_api::HostIdentity;
use aelocalizer_platform::hosts::AeHost;
use aelocalizer_translation::CancellationToken;
use serde_json::{Value, json};

use crate::Error;

const SEPARATOR: char = '\u{1f}';

/// Exact identifiers and English menu text observed on guest AE 18.0.1.1.
pub(crate) const VERIFIED_POPUP_KEYS: [(&str, &str, &str); 2] = [
    ("S_Glow", "S_Glow-0530", "Union"),
    ("S_Mosaic", "S_Mosaic-0530", "Union"),
];

pub(crate) const MISSING_NOTICE: &str =
    "当前构建尚未包含汉化引擎：无法从 AE 提取词条。可手动添加词条并记入词典。";
pub(crate) enum CatalogReport {
    #[cfg(windows)]
    Native(aelocalizer_popup_scan::ReadOnlyCatalog),
    Project {
        rows: Value,
        fallback_reason: String,
    },
}

pub(crate) fn catalog_target<'a>(
    running: &'a [AeHost],
    owned: Option<&HostIdentity>,
) -> Result<&'a AeHost, String> {
    if let Some(owned) = owned {
        return running
            .iter()
            .find(|host| {
                host.pid == owned.pid
                    && host.creation_time == owned.ctime
                    && aelocalizer_guard_runtime::sys::normalize_image(
                        &host.image.to_string_lossy(),
                    ) == aelocalizer_guard_runtime::sys::normalize_image(&owned.image)
            })
            .ok_or_else(|| "AE 已重新连接，请重新读取词条".into());
    }
    match running {
        [host] => Ok(host),
        [] => Err("请先打开 AE，再全量枚举。".into()),
        _ => Err(format!(
            "未连接汉化引擎时，全量枚举需要仅运行一个 AE（当前 {} 个）。",
            running.len()
        )),
    }
}

#[cfg(windows)]
pub(crate) fn read_catalog(
    root: &Path,
    host: &AeHost,
    cancel: &CancellationToken,
) -> io::Result<CatalogReport> {
    use aelocalizer_popup_scan::{CatalogTarget, enumerate_catalog};
    let cancelled = || cancel.is_cancelled();
    let native = enumerate_catalog(
        CatalogTarget {
            pid: host.pid,
            creation_time: host.creation_time,
            image: &host.image,
        },
        root,
        |flt_sha| exact_catalog_profile(host.version.as_deref()?, flt_sha, root),
        &cancelled,
    );
    let fallback_reason = match native {
        Ok(report) => return Ok(CatalogReport::Native(report)),
        Err(error) => error.to_string(),
    };
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "全量枚举已取消"));
    }
    let running = aelocalizer_platform::hosts::discover()?;
    if !matches!(running.as_slice(), [current] if current.pid == host.pid &&
        current.creation_time == host.creation_time && current.image == host.image)
    {
        return Err(io::Error::other(format!(
            "原生枚举不可用（{fallback_reason}）。回退到工程范围需要仅运行并打开原来的 AE。"
        )));
    }
    let rows = aelocalizer_platform::bridge::request(
        root,
        host,
        "catalog",
        json!({"readScope":"project"}),
        false,
        cancelled,
    )
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("原生枚举不可用（{fallback_reason}），读取当前工程失败：{error}"),
        )
    })?;
    Ok(CatalogReport::Project {
        rows,
        fallback_reason,
    })
}

#[cfg(not(windows))]
pub(crate) fn read_catalog(
    _root: &Path,
    _host: &AeHost,
    _cancel: &CancellationToken,
) -> io::Result<CatalogReport> {
    Err(io::Error::other("全量枚举需要 Windows 上运行的 AE"))
}

#[cfg(windows)]
fn exact_catalog_profile(
    version: &str,
    flt_sha: &str,
    root: &Path,
) -> Option<(aelocalizer_popup_scan::Profile, u64)> {
    let profile = aelocalizer_engine::get_profile(version, Some(flt_sha), Some(root)).ok()?;
    if !profile.enabled || profile.root_vtable == 0 || profile.match_pool == 0 {
        return None;
    }
    Some((
        aelocalizer_popup_scan::Profile {
            version: profile.version,
            flt_sha: profile.flt_sha,
            tdb_sha: profile.tdb_sha,
            group_vector: profile.group_vector,
            named_vector: profile.named_vector,
            named_map: profile.named_map,
            named_tree: profile.named_tree,
            display_cache: profile.display_cache,
            fc_vtable: profile.fc_vtable,
            manager: profile.manager,
            registry_vector: profile.registry_vector,
            name_get: profile.name_get,
            match_get: profile.match_get,
            category_get: profile.category_get,
            match_encoding: profile.match_encoding,
            match_pool: profile.match_pool,
            parent_get: profile.parent_get,
            stream_match_get: profile.stream_match_get,
            count_get: profile.count_get,
            count_bytes: profile.count_bytes,
            encoding: profile.encoding,
            enabled: profile.enabled,
        },
        profile.root_vtable,
    ))
}

/// Rows as typed in the capture pane; empty English or Chinese pairs are skipped.
pub(crate) struct Pair {
    pub en: String,
    pub zh: String,
}

pub(crate) fn missing(engine_available: bool) -> Value {
    let message = if engine_available {
        "启动汉化引擎，并在 AE 的效果控件中展开要提取的参数。"
    } else {
        MISSING_NOTICE
    };
    json!({
        "available": false,
        "seen": 0,
        "items": [],
        "channels": [message],
    })
}

pub(crate) fn from_live(
    snapshot: &Value,
    store: &DictStore,
    effect_names: &BTreeSet<&str>,
) -> Value {
    let typed = snapshot["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row["en"].as_str()?.trim(),
                row["kind"].as_str().unwrap_or("param"),
                row["painted"].as_bool()?,
            ))
        })
        .collect::<Vec<_>>();
    let miss_reasons = snapshot["miss"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["en"].as_str()?.trim(), row["why"].as_str()?)))
        .collect::<BTreeMap<_, _>>();
    let painted = typed
        .iter()
        .filter(|(_, _, painted)| *painted)
        .map(|(en, kind, _)| (*en, *kind))
        .collect::<BTreeSet<_>>();
    let typed_names = typed.iter().map(|(en, _, _)| *en).collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for (key, default_kind) in [("rows", "param"), ("scopes", "enum"), ("miss", "param")] {
        for row in snapshot[key].as_array().into_iter().flatten() {
            let Some(en) = row["en"].as_str().map(str::trim).filter(|en| {
                valid_source((en, en, en))
                    && !en.contains('|')
                    && en.bytes().any(|ch| ch.is_ascii_alphabetic())
                    && !en.chars().any(|ch| matches!(ch, '\u{3400}'..='\u{9fff}'))
            }) else {
                continue;
            };
            let kind = row["kind"].as_str().unwrap_or(default_kind);
            let effect_collision =
                kind == "param" && effect_names.contains(en) && row["painted"].is_null();
            let kind = if effect_collision { "effect" } else { kind };
            if (key == "miss" && !effect_collision && typed_names.contains(en))
                || !seen.insert((en, kind))
                || painted.contains(&(en, kind))
            {
                continue;
            }
            let target = store
                .lookup(en)
                .map(|entry| entry.zh.trim())
                .unwrap_or_default();
            let same = target == en;
            let stuck = !same && !target.is_empty();
            if stuck && row["painted"] != false && key != "miss" && !effect_collision {
                continue;
            }
            items.push(json!({
                "en": en, "kind": kind, "why": miss_reasons.get(en),
                "effect": row["effect"], "parameter": row["parameter"],
                "same": same && !effect_collision, "stuck": stuck && !effect_collision,
                "junk": effect_collision,
            }));
        }
    }
    items.sort_by_key(|row| (row["junk"] == true, row["stuck"] == true));
    json!({"available": true, "items": items, "seen": seen.len(), "channels":[]})
}

pub(crate) fn catalog_result(report: CatalogReport, snapshot: &Value, store: &DictStore) -> Value {
    match report {
        #[cfg(windows)]
        CatalogReport::Native(report) => native_catalog_rows(report, snapshot, store),
        CatalogReport::Project {
            rows,
            fallback_reason,
        } => {
            let mut result = catalog_rows(&rows, snapshot, store);
            result["source"] = json!("project");
            let scope = result["message"].as_str().unwrap_or_default();
            result["message"] = json!(format!("{scope}。原生枚举不可用（{fallback_reason}）"));
            result["fallbackReason"] = json!(fallback_reason);
            result
        }
    }
}

fn catalog_rows(report: &Value, snapshot: &Value, store: &DictStore) -> Value {
    let project_rows: Vec<_> = report["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let context = row["id"]
                .as_str()
                .and_then(|id| serde_json::from_str::<[String; 2]>(id).ok());
            json!({
                "en": row["name"], "kind": "param",
                "effect": context.as_ref().map(|pair| &pair[0]),
                "parameter": context.as_ref().map(|pair| &pair[1]),
            })
        })
        .collect();
    let (mut result, typed) = catalog_terms(&project_rows, Vec::new(), snapshot, store);
    result["message"] = json!(if typed {
        "采集范围：当前工程内已应用效果，含已观察的复选框和下拉项"
    } else {
        "采集范围：当前工程内已应用效果的参数名"
    });
    result
}

#[cfg(windows)]
fn native_catalog_rows(
    report: aelocalizer_popup_scan::ReadOnlyCatalog,
    snapshot: &Value,
    store: &DictStore,
) -> Value {
    // Report the number of distinct controls while retaining alternate labels
    // from instances of the same dynamic parameter.
    let parameter_count = report
        .parameters
        .iter()
        .map(|row| (&row.effect_match_name, &row.match_name))
        .collect::<BTreeSet<_>>()
        .len();
    let parameters: Vec<_> = report.parameters.into_iter().map(|row| {
        let en = if row.pf_name.is_empty() { row.display_name } else { row.pf_name };
        json!({"en":en,"kind":"param","effect":row.effect_match_name,"parameter":row.match_name})
    }).collect();
    let mut menu_terms = BTreeSet::new();
    let mut menus = Vec::new();
    for record in report.popup_records {
        if !record.text.bytes().all(|ch| (32..=126).contains(&ch)) {
            continue;
        }
        for en in record.text.split('|').map(str::trim) {
            if en.len() <= 64
                && en.bytes().any(|ch| ch.is_ascii_alphabetic())
                && menu_terms.insert(en.to_owned())
            {
                menus.push(json!({
                    "kind":"enum","effect":record.effect_match_name,
                    "parameter":record.match_name,"en":en
                }));
            }
        }
    }
    let seen = parameter_count + menus.len();
    let (mut result, _) = catalog_terms(&parameters, menus, snapshot, store);
    let message = if let Some(issue) = report.popup_issue {
        result["popupIssue"] = json!(issue);
        "采集范围：AE 内存中已加载效果的参数名。原生下拉项读取不可用。"
    } else {
        "采集范围：AE 内存中已加载效果的参数名和下拉项"
    };
    result["source"] = json!("live-loaded");
    result["seen"] = json!(seen);
    result["message"] = json!(message);
    result
}

fn catalog_terms(
    parameters: &[Value],
    mut menus: Vec<Value>,
    snapshot: &Value,
    store: &DictStore,
) -> (Value, bool) {
    let scopes: BTreeSet<_> = parameters.iter().filter_map(label_scope).collect();
    let checkboxes: Vec<_> = snapshot["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["kind"] == "checkbox"
                && row["painted"].is_boolean()
                && label_scope(row).is_some_and(|scope| scopes.contains(&scope))
        })
        .collect();
    let checkbox_scopes: BTreeSet<_> = checkboxes
        .iter()
        .filter_map(|row| label_scope(row))
        .collect();
    menus.extend(
        live_options(snapshot)
            .into_iter()
            .filter(|(effect, parameter, _)| {
                scopes.contains(&(effect.as_str(), parameter.as_str()))
            })
            .map(|(effect, parameter, en)| {
                json!({
                    "kind": "enum", "effect": effect, "parameter": parameter, "en": en,
                })
            }),
    );
    let typed = !checkboxes.is_empty() || !menus.is_empty();
    let mut seen = BTreeSet::new();
    let items: Vec<_> =
        checkboxes
            .into_iter()
            .chain(parameters.iter().filter(|row| {
                label_scope(row).is_none_or(|scope| !checkbox_scopes.contains(&scope))
            }))
            .chain(menus.iter())
            .filter_map(|row| {
                let en = catalog_term(row["en"].as_str()?, store)?;
                let kind = row["kind"].as_str().unwrap_or("param");
                seen.insert((en.clone(), kind)).then(|| {
                json!({"en":en,"kind":kind,"effect":row["effect"],"parameter":row["parameter"]})
            })
            })
            .collect();
    (
        json!({"available":true,"items":items,"seen":seen.len()}),
        typed,
    )
}

fn catalog_term(raw: &str, store: &DictStore) -> Option<String> {
    static PLACEHOLDER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^(Generic (Checkbox|Slider|Color|Point|Float|Layer|Menu|Angle)",
            r"|Float\w* \d+|Bool \d+|Int\w* \d+|Checkbox$|Slider$|",
            r"Floatxy \d+ [XY]$|Point \d+$|Color \d+$|Intxy \d+ [XY]$|",
            r"Norm Scalexy \d+ [XY]$|Mocha Data\d+$|Layer \d+$|",
            r"Menu \d+$|Group \d+$|Angle \d+$)"
        ))
        .expect("AE placeholder pattern")
    });
    let en = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if !valid_source((&en, &en, &en))
        || en.starts_with('<')
        || en.chars().any(|ch| matches!(ch, '\u{4e00}'..='\u{9fff}'))
        || placeholder.is_match(&en)
        || store.lookup(&en).is_some_and(|entry| !entry.zh.is_empty())
    {
        return None;
    }
    Some(en)
}

fn label_scope(row: &Value) -> Option<(&str, &str)> {
    Some((row["effect"].as_str()?, row["parameter"].as_str()?))
}

pub(crate) fn commit(store: &mut DictStore, path: &Path, pairs: &[Pair]) -> Result<Value, Error> {
    let mut saved = 0usize;
    for pair in pairs {
        let en = pair.en.trim();
        let zh = pair.zh.trim();
        if en.is_empty() || zh.is_empty() {
            continue;
        }
        store.upsert_user(en, zh, Some(true));
        saved += 1;
    }
    if saved > 0 {
        store.save(path)?;
    }
    let message = if saved == 0 {
        "没有可记入的译名".to_owned()
    } else {
        format!("已记入 {saved} 条译名")
    };
    Ok(json!({ "saved": saved, "message": message }))
}

pub(crate) fn effect_options(
    store: &DictStore,
    root: &Path,
    include_verified: bool,
    snapshot: &Value,
    engine_available: bool,
) -> Value {
    let (saved, unreadable) = match store.scoped_popup_overrides() {
        Some(entries) => (entries.clone(), false),
        None => match read_scoped_file(root) {
            Ok(entries) => (entries, false),
            Err(()) => (LayerEntries::new(), true),
        },
    };
    if unreadable {
        return json!({ "options": [], "message": "已保存的专属译名不可读。" });
    }
    let mut origins: BTreeMap<(String, String, String), &'static str> = BTreeMap::new();
    for key in saved.keys() {
        if let Some(source) = split_source(key) {
            origins.entry(source).or_insert("已保存");
        }
    }
    for key in live_options(snapshot) {
        origins.entry(key).or_insert("当前 AE");
    }
    if include_verified {
        for (effect, parameter, en) in VERIFIED_POPUP_KEYS {
            origins
                .entry((effect.to_owned(), parameter.to_owned(), en.to_owned()))
                .or_insert("已核验预置");
        }
    }
    let options: Vec<Value> = origins
        .iter()
        .map(|((effect, parameter, en), origin)| {
            let key = join_source(effect, parameter, en);
            json!({
                "effect": effect,
                "parameter": parameter,
                "en": en,
                "label": format!("{effect} / {parameter} / {en} · {origin}"),
                "zh": saved.get(&key).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let message = if snapshot.is_object() {
        if options.is_empty() {
            "请在 AE 中展开下拉菜单，再读取可编辑的选项。"
        } else {
            ""
        }
    } else if options.is_empty() && engine_available {
        "启动汉化引擎，并在 AE 中展开下拉菜单以读取可编辑的选项。"
    } else if options.is_empty() {
        "没有可编辑的专属译名：当前构建尚未包含汉化引擎，无法采集 AE 菜单。"
    } else if engine_available {
        "可编辑已保存或已核验的专属译名。展开 AE 下拉菜单后可采集新条目。"
    } else {
        "可编辑已保存或已核验的专属译名；当前构建无法采集新的 AE 菜单项。"
    };
    json!({ "options": options, "message": message })
}

fn live_options(snapshot: &Value) -> BTreeSet<(String, String, String)> {
    let mut result = BTreeSet::new();
    for row in snapshot["popup_definitions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let (Some(effect), Some(parameter), Some(options)) = (
            row["effect"].as_str(),
            row["parameter"].as_str(),
            row["options"].as_array(),
        ) {
            for en in options.iter().filter_map(Value::as_str).map(str::trim) {
                if valid_source((effect, parameter, en)) {
                    result.insert((effect.into(), parameter.into(), en.into()));
                }
            }
        }
    }
    for row in snapshot["scopes"].as_array().into_iter().flatten() {
        if let (Some(effect), Some(parameter), Some(en)) = (
            row["effect"].as_str(),
            row["parameter"].as_str(),
            row["en"].as_str().map(str::trim),
        ) && row["source"] == "paint"
            && valid_source((effect, parameter, en))
        {
            result.insert((effect.into(), parameter.into(), en.into()));
        }
    }
    result
}

pub(crate) fn save_effect_option(
    store: &mut DictStore,
    path: &Path,
    root: &Path,
    effect: &str,
    parameter: &str,
    en: &str,
    zh: &str,
    snapshot: &Value,
) -> Result<Value, Error> {
    let source = (effect, parameter, en);
    let zh = zh.trim();
    if !valid_source(source) || !valid_zh(zh) {
        return Err(Error::Input("译名不能包含换行或竖线，且最多 120 字。"));
    }
    let verified = VERIFIED_POPUP_KEYS.contains(&source);
    let saved = !verified && {
        let state = effect_options(store, root, false, snapshot, false);
        state["options"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["effect"] == effect && row["parameter"] == parameter && row["en"] == en
            })
        })
    };
    if !verified && !saved {
        return Err(Error::Input(
            "未能确认此选项所属参数；当前构建无法采集 AE 下拉菜单。",
        ));
    }
    let mut data =
        current_overrides(store, root).map_err(|()| Error::Input("已保存的专属译名不可读。"))?;
    let key = join_source(effect, parameter, en);
    let original = store.scoped_popup_overrides().cloned();
    if zh.is_empty() {
        data.remove(&key);
    } else {
        if data.len() >= 3000 && !data.contains_key(&key) {
            return Err(Error::Input("覆盖词条已达上限"));
        }
        data.insert(key, zh.to_owned());
    }
    store.set_scoped_popup_overrides(Some(data));
    if let Err(error) = store.save(path) {
        store.set_scoped_popup_overrides(original);
        return Err(error.into());
    }
    Ok(json!({ "message": "已保存到当前配置，尚未确认引擎读取。" }))
}

pub(crate) struct HistoryLock<'a> {
    pub batch_id: &'a str,
    pub kind: &'a str,
    pub effect: &'a str,
    pub parameter: &'a str,
    pub en: &'a str,
    pub zh: &'a str,
}

pub(crate) fn lock_history_row(
    store: &mut DictStore,
    path: &Path,
    lock: HistoryLock<'_>,
) -> Result<Value, Error> {
    let zh = lock.zh.trim();
    if zh.is_empty() || zh.chars().count() > 120 || zh.contains(['|', SEPARATOR, '\0', '\n', '\r'])
    {
        return Err(Error::Input(
            "请输入 1–120 字的译名，译名不能包含竖线或换行。",
        ));
    }
    let kind = match lock.kind {
        "enum" => AutoKind::Enum,
        "checkbox" => AutoKind::Checkbox,
        _ => AutoKind::Param,
    };
    let ok = store.edit_auto_term(
        path,
        lock.batch_id,
        AutoRow::new(kind, lock.effect, lock.parameter, lock.en, zh),
    )?;
    Ok(json!({
        "ok": ok,
        "message": if ok { "已锁定此译名。" } else { "未找到该自动补译条目。" },
    }))
}

pub(crate) fn undo_history_batch(
    store: &mut DictStore,
    path: &Path,
    batch_id: &str,
) -> Result<Value, Error> {
    let revision = store.revision();
    let removed = store.undo_auto_batch(path, batch_id)?;
    let changed = store.revision() != revision;
    let message = if !changed {
        "这批补译已不在记录中。".to_owned()
    } else if removed == 0 {
        "已撤销此批，锁定译名已保留。".to_owned()
    } else {
        format!("已撤销 {removed} 条补译。")
    };
    Ok(json!({ "removed": removed, "message": message }))
}

pub(crate) fn current_overrides(store: &DictStore, root: &Path) -> Result<LayerEntries, ()> {
    match store.scoped_popup_overrides() {
        Some(entries) => Ok(entries.clone()),
        None => read_scoped_file(root),
    }
}

fn read_scoped_file(root: &Path) -> Result<LayerEntries, ()> {
    let path = root.join("engine_dict").join("scoped_popup.json");
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(LayerEntries::new()),
        Err(_) => Err(()),
    }
}

fn split_source(key: &str) -> Option<(String, String, String)> {
    let mut parts = key.split(SEPARATOR);
    let effect = parts.next()?;
    let parameter = parts.next()?;
    let en = parts.next()?;
    if parts.next().is_some() || effect.is_empty() || parameter.is_empty() || en.is_empty() {
        return None;
    }
    Some((effect.to_owned(), parameter.to_owned(), en.to_owned()))
}

fn join_source(effect: &str, parameter: &str, en: &str) -> String {
    format!("{effect}{SEPARATOR}{parameter}{SEPARATOR}{en}")
}

fn valid_source((effect, parameter, en): (&str, &str, &str)) -> bool {
    [effect, parameter, en].iter().all(|field| {
        !field.is_empty()
            && field.chars().count() <= 256
            && !field.contains(['\0', SEPARATOR, '\n', '\r'])
    })
}

fn valid_zh(zh: &str) -> bool {
    zh.chars().count() <= 120 && !zh.contains(['|', SEPARATOR, '\0', '\n', '\r'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_terms_keep_native_types_and_unapplied_translation_evidence() {
        let mut store = DictStore::default();
        store.upsert_user("Enable", "启用", None);
        store.upsert_user("Blur Size", "模糊大小", None);
        store.upsert_user("Threshold", "Threshold", None);

        let snapshot = json!({
            "rows": [
                {"en":"Enable","kind":"checkbox","painted":false},
                {"en":"Blur Size","kind":"param","painted":false},
                {"en":"Blur Size","kind":"param","painted":true},
                {"en":"Threshold","kind":"param","painted":false}
            ],
            "scopes": [{"en":"Threshold","kind":"enum"}],
            "miss": [{"en":"Enable","why":"capacity"},{"en":"Sample Effect","why":"missing"}]
        });
        let result = from_live(&snapshot, &store, &BTreeSet::from(["Sample Effect"]));
        let rows = result["items"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().any(|row| row["kind"] == "checkbox"
            && row["en"] == "Enable"
            && row["stuck"] == true
            && row["why"] == "capacity"));
        assert!(rows.iter().any(|row| row["kind"] == "effect"
            && row["en"] == "Sample Effect"
            && row["junk"] == true));
        assert_eq!(
            rows.iter()
                .filter(|row| row["en"] == "Threshold" && row["same"] == true)
                .count(),
            2
        );
    }

    #[test]
    fn project_catalog_only_supplements_controls_in_reported_scopes() {
        let project = json!({"parameters":[
            {"id":"[\"Sample Effect\",\"Enable-ID\"]","name":"Enable"},
            {"id":"[\"Sample Effect\",\"Blend-ID\"]","name":"Blend"},
            {"id":"[\"Sample Effect\",\"Radius-ID\"]","name":"Radius"}
        ]});
        let captured = json!({
            "rows": [
                {"kind":"checkbox","effect":"Sample Effect","parameter":"Enable-ID","en":"Enable","painted":false},
                {"kind":"checkbox","effect":"Other Effect","parameter":"Other-ID","en":"Unrelated","painted":false}
            ],
            "popup_definitions": [
                {"effect":"Sample Effect","parameter":"Blend-ID","options":["Sample Union"]},
                {"effect":"Other Effect","parameter":"Other-ID","options":["Unrelated Union"]}
            ]
        });

        let result = catalog_rows(&project, &captured, &DictStore::default());
        assert!(result["message"].as_str().unwrap().contains("当前工程"));
        let rows = result["items"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter()
                .any(|row| row["en"] == "Enable" && row["kind"] == "checkbox")
        );
        assert!(
            rows.iter()
                .any(|row| row["en"] == "Sample Union" && row["kind"] == "enum")
        );
        assert!(rows.iter().all(|row| row["effect"] == "Sample Effect"));
    }

    #[test]
    fn catalog_can_read_a_single_host_without_a_guard_and_prefers_owned_identity() {
        let host = |pid, creation_time, folder: &str| AeHost {
            pid,
            creation_time,
            image: std::path::PathBuf::from(folder).join("AfterFX.exe"),
            version: None,
            editor_visible: false,
            foreground: false,
        };
        let first = host(200, 19, "2024");
        let second = host(201, 20, "2026");
        let mut owned = HostIdentity {
            pid: second.pid,
            ctime: second.creation_time,
            image: second.image.display().to_string(),
        };
        assert_eq!(
            catalog_target(std::slice::from_ref(&first), None).unwrap(),
            &first
        );
        let running = [first, second];
        assert!(
            catalog_target(&running, None)
                .unwrap_err()
                .contains("当前 2 个")
        );
        assert_eq!(catalog_target(&running, Some(&owned)).unwrap(), &running[1]);
        owned.ctime -= 1;
        assert!(catalog_target(&running, Some(&owned)).is_err());
        assert!(catalog_target(&[], None).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn native_catalog_uses_registered_names_and_skips_already_translated_or_generated_text() {
        use aelocalizer_popup_scan::{ParameterEntry, PopupRecord, ReadOnlyCatalog};
        let parameter = |id: &str, pf: &str, display: &str| ParameterEntry {
            effect_match_name: "QA Effect".into(),
            match_name: id.into(),
            pf_name: pf.into(),
            display_name: display.into(),
            address: 0,
            guid: [0; 16],
            parent: 0,
            path: vec![],
            display_cache_ok: true,
        };
        let popup = PopupRecord {
            effect_match_name: "QA Effect".into(),
            match_name: "blend".into(),
            address: 0,
            guid: String::new(),
            parent: 0,
            pointer: 0,
            offset: 0,
            raw: String::new(),
            original: String::new(),
            text: "Multiply|Screen|123|Screen".into(),
            capacity: 0,
        };
        let report = ReadOnlyCatalog {
            parameters: vec![
                parameter("blend", "Blend   Mode", "显示缓存"),
                parameter("blend", "Dynamic Blend Mode", "Dynamic Blend Mode"),
                parameter("blend", "Blend Mode", "Duplicate Display Name"),
                parameter("placeholder", "Generic Slider 23", "Display"),
                parameter("known", "Spread", "Display"),
                parameter("translated", "原生中文", "English Cache"),
                parameter("display", "", "Opacity Variation"),
            ],
            popup_records: vec![popup],
            popup_issue: None,
        };
        let mut store = DictStore::default();
        store.upsert_user("Spread", "扩散", None);
        store.upsert_user("Multiply", "正片叠底", None);
        let result = native_catalog_rows(report, &Value::Null, &store);
        assert_eq!(result["source"], "live-loaded");
        assert_eq!(result["seen"], 7);
        let rows = result["items"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().any(|row| row["en"] == "Blend Mode"));
        assert!(rows.iter().any(|row| row["en"] == "Dynamic Blend Mode"));
        assert!(rows.iter().any(|row| row["en"] == "Opacity Variation"));
        assert!(
            rows.iter()
                .any(|row| row["en"] == "Screen" && row["kind"] == "enum")
        );
    }

    #[cfg(windows)]
    #[test]
    fn exact_catalog_profiles_keep_the_four_complete_formal_builtin_layouts() {
        let root = tempfile::tempdir().unwrap();
        for (version, complete) in [
            ("18.2.0.37", false),
            ("18.2.1.8", true),
            ("22.6.0.64", false),
            ("23.0.0.59", false),
            ("25.3.0.71", true),
            ("26.0.0.67", true),
            ("26.5.0.89", true),
        ] {
            let exact = aelocalizer_engine::candidates(version, None).pop().unwrap();
            assert_eq!(
                exact_catalog_profile(version, &exact.flt_sha, root.path()).is_some(),
                complete,
                "{version}"
            );
            assert!(exact_catalog_profile(version, "wrong digest", root.path()).is_none());
        }
    }
}
