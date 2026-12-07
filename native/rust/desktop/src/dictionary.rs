use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use aelocalizer_dictionary::{DictStore, Error as DictionaryError, LayerEntries, write_pack};
use encoding_rs::GBK;
use serde_json::{Value, json};

use crate::{Error, names};

pub(crate) struct Dictionary {
    pub path: PathBuf,
    store: Option<DictStore>,
}

impl Dictionary {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("store.json"),
            store: None,
        }
    }

    pub fn store(&mut self) -> Result<&mut DictStore, Error> {
        if self.store.is_none() {
            self.store = Some(DictStore::load(&self.path)?);
        }
        self.store.as_mut().ok_or(Error::Input("词典未载入"))
    }

    pub fn view(&mut self, query: &str) -> Result<Value, Error> {
        let query = query.trim().to_lowercase();
        let path = self.path.clone();
        let undo = path.with_file_name("dictionary-clear-undo.json");
        let store = self.store()?;
        let mut rows: Vec<_> = store
            .resolve()
            .values()
            .filter(|row| {
                query.is_empty()
                    || row.key.to_lowercase().contains(&query)
                    || row.zh.to_lowercase().contains(&query)
            })
            .map(|row| {
                json!({
                    "key": row.key,
                    "zh": row.zh,
                    "layer": row.layer,
                    "priority": row.priority,
                    "locked": row.locked,
                "note": row.note,
                    "gauge": describe(&row.key, &row.zh),
                })
            })
            .collect();
        let scoped = store.auto_scope_entries();
        let clear_count = effective_clear_count(store, &path).ok();
        for (scope, (zh, locked)) in scoped {
            let mut parts = scope.rsplit('\u{1f}');
            let (Some(en), Some(parameter), Some(effect)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let label = format!("{effect} / {parameter}");
            if query.is_empty()
                || en.to_lowercase().contains(&query)
                || zh.to_lowercase().contains(&query)
                || label.to_lowercase().contains(&query)
            {
                rows.push(json!({
                    "key": en, "zh": zh, "layer": if locked { "auto_locked" } else { "auto" },
                    "locked": locked, "scopeKey": scope, "scopeLabel": label, "gauge": "按效果和参数应用",
                }));
            }
        }
        Ok(json!({
            "rows": rows, "count": store.resolve().len(),
            "clearCount": clear_count,
            "packs": store.packs().collect::<Vec<_>>(),
            "canUndoClear": store.clear_undo_available(&undo),
        }))
    }

    pub fn save_word(&mut self, key: &str, zh: &str) -> Result<Value, Error> {
        let key = key.trim();
        let zh = zh.trim();
        if key.is_empty() {
            return Err(Error::Input("请填写英文原名"));
        }
        let path = self.path.clone();
        let mut updated = DictStore::load(&path)?;
        if zh.is_empty() {
            updated.remove_user(key);
        } else {
            updated.upsert_user(key, zh, Some(true));
        }
        updated.save(&path)?;
        self.store = Some(updated);
        self.view("")
    }

    pub fn save_draft_words(&mut self, words: LayerEntries) -> Result<(), Error> {
        let path = self.path.clone();
        self.store()?.save_user_entries(&path, words)?;
        Ok(())
    }

    pub fn save_scoped(&mut self, key: &str, zh: &str) -> Result<Value, Error> {
        let path = self.path.clone();
        let mut updated = DictStore::load(&path)?;
        if !updated.edit_auto_scope(&path, key, zh)? {
            return Err(Error::Input("无法保存该词条，请核对译名后重试"));
        }
        self.store = Some(updated);
        Ok(json!({ "message": "已保存并锁定译名" }))
    }

    pub fn import_effect_names(&mut self, path: &Path) -> Result<Value, Error> {
        let names: Value = serde_json::from_slice(&fs::read(path)?)?;
        let names = names
            .as_object()
            .ok_or(Error::Input("效果名表应为 JSON 对象"))?;
        let entries: LayerEntries = names
            .iter()
            .filter_map(|(key, value)| {
                let text = value.as_str()?.trim();
                (!key.trim().is_empty() && !text.is_empty())
                    .then(|| (key.to_owned(), text.to_owned()))
            })
            .collect();
        if entries.is_empty() {
            return Err(Error::Input("效果名表为空"));
        }
        let mut updated = DictStore::load(&self.path)?;
        let added = updated.merge_builtin(entries);
        if added > 0 {
            updated.save(&self.path)?;
            self.store = Some(updated);
        }
        Ok(json!({ "message": format!("已载入 {added} 条新效果名") }))
    }

    pub fn replace_store(&mut self, store: DictStore) {
        self.store = Some(store);
    }

    pub fn reload(&mut self) -> Result<&mut DictStore, Error> {
        self.store = Some(DictStore::load(&self.path)?);
        self.store()
    }

    pub fn preview_pack(&mut self, path: &Path) -> Result<Value, Error> {
        let preview = self.store()?.preview_import(&fs::read(path)?)?;
        Ok(json!({ "preview": preview.summary(), "verified": preview.verify_ok }))
    }

    pub fn import_pack(&mut self, path: &Path) -> Result<Value, Error> {
        let mut updated = DictStore::load(&self.path)?;
        let info = updated.import_pack(&fs::read(path)?, true)?;
        updated.save(&self.path)?;
        self.store = Some(updated);
        Ok(json!({ "pack": info }))
    }

    pub fn export_pack(&mut self, path: &Path) -> Result<Value, Error> {
        let data = self
            .store()?
            .export_resolved(aelocalizer_platform::updater::APP_VERSION)?;
        write_pack(path, &data)?;
        Ok(json!({ "path": path }))
    }

    pub fn clear(&mut self) -> Result<Value, Error> {
        let path = self.path.clone();
        let store = self.store()?;
        let legacy = legacy_popup(store, &path)?;
        if let Err(error) = store.clear(&path, legacy) {
            if matches!(error, DictionaryError::ConcurrentUpdate) {
                self.store = None;
            }
            return Err(error.into());
        }
        self.view("")
    }

    pub fn clear_count(&mut self) -> Result<usize, Error> {
        let path = self.path.clone();
        effective_clear_count(self.store()?, &path)
    }

    pub fn undo_clear(&mut self) -> Result<Value, Error> {
        let path = self.path.clone();
        let undo = path.with_file_name("dictionary-clear-undo.json");
        let mut updated = DictStore::load(&path)?;
        let legacy = legacy_popup(&updated, &path)?;
        updated.undo_clear(&path, &undo, legacy)?;
        self.store = Some(updated);
        self.view("")
    }
}

fn effective_clear_count(store: &DictStore, path: &Path) -> Result<usize, Error> {
    let packaged = names::packaged_effect_names(store)?;
    let auto_params = store.auto_param_entries();
    let auto_popups = store.auto_popup_entries();
    let legacy = legacy_popup(store, path)?;
    let scoped = store.scoped_popup_overrides().or(legacy.as_ref());
    Ok(store
        .resolve()
        .keys()
        .chain(packaged.keys())
        .chain(auto_params.keys())
        .chain(auto_popups.keys())
        .chain(scoped.into_iter().flat_map(|entries| entries.keys()))
        .collect::<BTreeSet<_>>()
        .len())
}

fn legacy_popup(store: &DictStore, path: &Path) -> Result<Option<LayerEntries>, Error> {
    if store.scoped_popup_overrides().is_some() {
        return Ok(None);
    }
    let path = path.with_file_name("engine_dict").join("scoped_popup.json");
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn describe(key: &str, zh: &str) -> String {
    let (encoded, _, unencodable) = GBK.encode(zh);
    if unencodable {
        return "GBK 无法编码".into();
    }
    let available = key.len();
    if encoded.len() <= available {
        format!("GBK {} / {available} 字节", encoded.len())
    } else {
        format!("GBK 超出 {} 字节", encoded.len() - available)
    }
}
