use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    DictPack, Error, LayerEntries, PackBuildOptions, Result, atomic_write, build_pack,
    parent_directory, read_optional, read_pack, sha256,
};

const SCHEMA: &str = "aeloc-store/1";
const STATE_SCHEMA: &str = "aeloc-store-state/1";
const PROJECTION_REVISION: &str = "_aeloc_state_revision";
const LEGACY_FIELDS: [&str; 4] = ["builtin", "user", "user_locked", "packs"];
const EXTENDED_FIELDS: [&str; 4] = [
    "include_packaged_effect_names",
    "auto_batches",
    "locked_auto_terms",
    "scoped_popup_overrides",
];
const AUTO_SEPARATOR: char = '\u{1f}';
const PARAM_PREFIX: &str = "param\u{1f}";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Builtin,
    Pack,
    User,
    UserLocked,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Pack => "pack",
            Self::User => "user",
            Self::UserLocked => "user_locked",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Resolution {
    pub key: String,
    pub zh: String,
    pub layer: Layer,
    pub priority: i64,
    pub locked: bool,
    pub note: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PackInfo {
    #[serde(rename = "id")]
    pub pack_id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub license: String,
    pub entries: usize,
    pub glossary: usize,
    pub signed: bool,
    pub verify_msg: String,
    pub enabled: bool,
    pub order: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportPreview {
    #[serde(skip)]
    pub pack: DictPack,
    pub verify_ok: bool,
    pub verify_msg: String,
    pub new: Vec<String>,
    /// Each item contains the key, current resolved translation, and pack translation.
    pub overwrite_user: Vec<(String, String, String)>,
    pub identical: Vec<String>,
    pub blocked: Vec<String>,
}

impl ImportPreview {
    pub fn summary(&self) -> String {
        format!(
            "新增 {} 条，译名不同 {} 条，相同 {} 条，被你的锁定词条挡住 {} 条",
            self.new.len(),
            self.overwrite_user.len(),
            self.identical.len(),
            self.blocked.len()
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoKind {
    Param,
    Checkbox,
    Enum,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AutoRow {
    pub kind: AutoKind,
    pub effect: String,
    pub parameter: String,
    pub en: String,
    pub zh: String,
}

impl AutoRow {
    pub fn new(kind: AutoKind, effect: &str, parameter: &str, en: &str, zh: &str) -> Self {
        Self {
            kind,
            effect: effect.into(),
            parameter: parameter.into(),
            en: en.into(),
            zh: zh.into(),
        }
    }

    pub fn scope_key(&self) -> String {
        let mut key = String::new();
        if self.kind != AutoKind::Enum {
            key.push_str(PARAM_PREFIX);
        }
        key.push_str(&self.effect);
        key.push(AUTO_SEPARATOR);
        key.push_str(&self.parameter);
        key.push(AUTO_SEPARATOR);
        key.push_str(&self.en);
        key
    }

    fn normalized(mut self) -> Option<Self> {
        for (field, maximum) in [
            (&mut self.effect, 256),
            (&mut self.parameter, 256),
            (&mut self.en, 256),
            (&mut self.zh, 120),
        ] {
            if !valid_auto_text(field.trim(), maximum) {
                return None;
            }
            if field.len() != field.trim().len() {
                *field = field.trim().into();
            }
        }
        Some(self)
    }
}

fn valid_auto_text(text: &str, maximum: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= maximum
        && !text.contains(['\0', AUTO_SEPARATOR, '\r', '\n', '|'])
}

fn valid_locked_auto_key(key: &str, zh: &str) -> bool {
    let parts: Vec<_> = key.split(AUTO_SEPARATOR).collect();
    let context = match parts.as_slice() {
        ["param", rest @ ..] if rest.len() == 3 => rest,
        [_, _, _] => parts.as_slice(),
        _ => return false,
    };
    context
        .iter()
        .all(|field| valid_auto_text(field.trim(), 256))
        && valid_auto_text(zh.trim(), 120)
}

#[derive(Clone, Debug, Serialize)]
pub struct AutoBatch {
    pub id: String,
    pub origin: String,
    pub created: Value,
    pub count: usize,
    pub rows: Vec<AutoHistoryRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AutoHistoryRow {
    #[serde(flatten)]
    pub row: AutoRow,
    pub locked: bool,
}

#[derive(Serialize)]
struct SavedBatch {
    id: String,
    origin: String,
    created: Value,
    rows: Vec<AutoRow>,
}

#[derive(Serialize)]
struct PackRecord {
    #[serde(flatten)]
    info: PackInfo,
    data: Map<String, Value>,
}

#[derive(Serialize)]
struct Snapshot {
    schema: &'static str,
    builtin: LayerEntries,
    user: LayerEntries,
    user_locked: LayerEntries,
    include_packaged_effect_names: bool,
    auto_batches: Vec<SavedBatch>,
    locked_auto_terms: LayerEntries,
    scoped_popup_overrides: Option<LayerEntries>,
    packs: Vec<PackRecord>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            builtin: LayerEntries::new(),
            user: LayerEntries::new(),
            user_locked: LayerEntries::new(),
            include_packaged_effect_names: true,
            auto_batches: Vec::new(),
            locked_auto_terms: LayerEntries::new(),
            scoped_popup_overrides: None,
            packs: Vec::new(),
        }
    }
}

#[derive(Default)]
enum ClearUndo {
    #[default]
    Legacy,
    Unavailable,
    Snapshot(Value),
}

#[derive(Debug, Eq, PartialEq)]
struct DiskStamp {
    state: Option<String>,
    projection: Option<String>,
}

impl DiskStamp {
    fn from_bytes(state: Option<&[u8]>, projection: Option<&[u8]>) -> Self {
        Self {
            state: state.map(sha256),
            projection: projection.map(sha256),
        }
    }
}

/// The active layered dictionary. Scoped automatic terms stay separate from global resolution.
#[derive(Default)]
pub struct DictStore {
    snapshot: Snapshot,
    clear_undo: ClearUndo,
    cache: OnceLock<BTreeMap<String, Resolution>>,
    disk_stamp: Option<(PathBuf, DiskStamp)>,
    revision: u64,
}

impl DictStore {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn changed(&mut self) {
        self.cache.take();
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn include_packaged_effect_names(&self) -> bool {
        self.snapshot.include_packaged_effect_names
    }

    pub fn set_include_packaged_effect_names(&mut self, include: bool) {
        self.snapshot.include_packaged_effect_names = include;
        self.changed();
    }

    pub fn scoped_popup_overrides(&self) -> Option<&LayerEntries> {
        self.snapshot.scoped_popup_overrides.as_ref()
    }

    pub fn set_scoped_popup_overrides(&mut self, entries: Option<LayerEntries>) {
        self.snapshot.scoped_popup_overrides = entries;
        self.changed();
    }

    pub fn set_builtin(&mut self, mut entries: LayerEntries) {
        entries.retain(|_, zh| !zh.is_empty());
        self.snapshot.builtin = entries;
        self.changed();
    }

    pub fn merge_builtin(&mut self, entries: LayerEntries) -> usize {
        let before = self.snapshot.builtin.len();
        for (key, zh) in entries.into_iter().filter(|(_, zh)| !zh.is_empty()) {
            self.snapshot.builtin.entry(key).or_insert(zh);
        }
        let added = self.snapshot.builtin.len() - before;
        if added > 0 {
            self.changed();
        }
        added
    }

    pub fn set_user(&mut self, mut entries: LayerEntries, locked: bool) {
        entries.retain(|_, zh| !zh.is_empty());
        if locked {
            self.snapshot.user_locked = entries;
        } else {
            self.snapshot.user = entries;
        }
        self.changed();
    }

    /// Pass `None` to retain the key's current lock state.
    pub fn upsert_user(&mut self, key: &str, zh: &str, locked: Option<bool>) {
        let locked = locked.unwrap_or_else(|| self.snapshot.user_locked.contains_key(key));
        let (selected, other) = if locked {
            (&mut self.snapshot.user_locked, &mut self.snapshot.user)
        } else {
            (&mut self.snapshot.user, &mut self.snapshot.user_locked)
        };
        other.remove(key);
        selected.insert(key.to_owned(), zh.to_owned());
        self.changed();
    }

    pub fn remove_user(&mut self, key: &str) -> bool {
        let user = self.snapshot.user.remove(key).is_some();
        let locked = self.snapshot.user_locked.remove(key).is_some();
        if user || locked {
            self.changed();
        }
        user || locked
    }

    /// Commit accepted draft words while keeping the lock state of existing words.
    pub fn save_user_entries(&mut self, path: &Path, entries: LayerEntries) -> Result<bool> {
        let original_user = self.snapshot.user.clone();
        let original_locked = self.snapshot.user_locked.clone();
        for (key, zh) in entries {
            let dest = if self.snapshot.user_locked.contains_key(&key) {
                &mut self.snapshot.user_locked
            } else {
                &mut self.snapshot.user
            };
            dest.insert(key, zh);
        }
        match self.save(path) {
            Ok(synced) => {
                self.changed();
                Ok(synced)
            }
            Err(error) => {
                self.snapshot.user = original_user;
                self.snapshot.user_locked = original_locked;
                Err(error)
            }
        }
    }

    pub fn packs(&self) -> impl Iterator<Item = &PackInfo> {
        self.snapshot.packs.iter().map(|pack| &pack.info)
    }

    pub fn preview_import(&self, data: &[u8]) -> Result<ImportPreview> {
        let pack = read_pack(data)?;
        let verification = pack.verification();
        let mut preview = ImportPreview {
            pack,
            verify_ok: verification.is_ok(),
            verify_msg: verification
                .map(str::to_owned)
                .unwrap_or_else(|error| error.to_string()),
            new: Vec::new(),
            overwrite_user: Vec::new(),
            identical: Vec::new(),
            blocked: Vec::new(),
        };
        if preview.verify_ok {
            for (key, entry) in &preview.pack.entries {
                let zh = entry["zh"].as_str().expect("validated dictionary entry");
                if self.snapshot.user_locked.contains_key(key) {
                    preview.blocked.push(key.clone());
                } else {
                    match self.lookup(key) {
                        None => preview.new.push(key.clone()),
                        Some(current) if current.zh == zh => preview.identical.push(key.clone()),
                        Some(current) => preview.overwrite_user.push((
                            key.clone(),
                            current.zh.clone(),
                            zh.to_owned(),
                        )),
                    }
                }
            }
        }
        Ok(preview)
    }

    /// Verify, then install or replace the pack and move it to the end of import order.
    pub fn import_pack(&mut self, data: &[u8], enabled: bool) -> Result<PackInfo> {
        let pack = read_pack(data)?;
        let verify_msg = pack.verification()?.to_owned();
        let id = string_field(&pack.manifest, "id", "");
        let info = PackInfo {
            name: string_field(
                &pack.manifest,
                "name",
                if id.is_empty() {
                    "未命名词典"
                } else {
                    &id
                },
            ),
            version: string_field(&pack.manifest, "version", "0.0.0"),
            author: string_field(&pack.manifest, "author", ""),
            license: string_field(&pack.manifest, "license", ""),
            pack_id: id,
            entries: pack.entries.len(),
            glossary: pack.glossary.as_ref().map_or(0, Map::len),
            signed: pack.signed(),
            verify_msg,
            enabled,
            order: self.snapshot.packs.len() as i64,
        };
        self.snapshot
            .packs
            .retain(|record| record.info.pack_id != info.pack_id);
        self.snapshot.packs.push(PackRecord {
            info: info.clone(),
            data: pack.entries,
        });
        self.changed();
        Ok(info)
    }

    pub fn set_pack_enabled(&mut self, id: &str, enabled: bool) {
        for record in self
            .snapshot
            .packs
            .iter_mut()
            .filter(|record| record.info.pack_id == id)
        {
            record.info.enabled = enabled;
        }
        self.changed();
    }

    pub fn remove_pack(&mut self, id: &str) -> bool {
        let before = self.snapshot.packs.len();
        self.snapshot
            .packs
            .retain(|record| record.info.pack_id != id);
        self.changed();
        self.snapshot.packs.len() < before
    }

    pub fn export_resolved(&self, version: &str) -> Result<Vec<u8>> {
        let entries: Map<String, Value> = self.resolve().iter().filter(|(_, entry)| !entry.zh.is_empty()).map(|(key, entry)| {
            (key.clone(), json!({"zh": entry.zh, "priority": 50, "note": format!("来源:{}", entry.layer.as_str())}))
        }).collect();
        if entries.is_empty() {
            return Err(Error::State("词典为空，没有可导出的内容"));
        }
        build_pack(
            &PackBuildOptions {
                pack_id: "com.aelocalizer.user-backup".into(),
                name: "AeLocalizer 词典备份".into(),
                version: version.into(),
                author: "AeLocalizer".into(),
                applies_to: Some(
                    json!({"aeVersions": ["2021", "2022", "2023", "2024", "2025", "2026"], "plugins": [], "encoding": "auto"}),
                ),
                description: format!("当前生效词条的完整备份（{} 条）", entries.len()),
                ..PackBuildOptions::default()
            },
            &entries,
        )
    }

    pub fn clear_resolution_cache(&mut self) {
        self.cache.take();
    }

    pub fn resolve(&self) -> &BTreeMap<String, Resolution> {
        self.cache.get_or_init(|| {
            let mut resolved = BTreeMap::new();
            overlay(&mut resolved, &self.snapshot.builtin, Layer::Builtin, 0);
            for record in self
                .snapshot
                .packs
                .iter()
                .filter(|record| record.info.enabled)
            {
                for (key, entry) in &record.data {
                    if let Some(zh) = entry.get("zh").and_then(Value::as_str) {
                        let priority = entry.get("priority").and_then(integer_value).unwrap_or(50);
                        resolved.insert(
                            key.clone(),
                            Resolution {
                                key: key.clone(),
                                zh: zh.into(),
                                priority,
                                layer: Layer::Pack,
                                locked: false,
                                note: record.info.name.clone(),
                            },
                        );
                    }
                }
            }
            overlay(&mut resolved, &self.snapshot.user, Layer::User, 100);
            overlay(
                &mut resolved,
                &self.snapshot.user_locked,
                Layer::UserLocked,
                999,
            );
            resolved
        })
    }

    pub fn lookup(&self, key: &str) -> Option<&Resolution> {
        self.resolve().get(key)
    }

    pub fn stats(&self) -> BTreeMap<String, usize> {
        let resolved = self.resolve();
        let mut counts = BTreeMap::from([("total".into(), resolved.len())]);
        for result in resolved.values() {
            *counts
                .entry(format!("layer:{}", result.layer.as_str()))
                .or_default() += 1;
        }
        counts
    }

    /// Save unseen effect-scoped terms as one batch after the dictionary commit succeeds.
    pub fn save_auto_batch(
        &mut self,
        path: &Path,
        rows: impl IntoIterator<Item = AutoRow>,
        origin: &str,
    ) -> Result<Option<AutoBatch>> {
        let mut used: BTreeSet<_> = self.snapshot.locked_auto_terms.keys().cloned().collect();
        used.extend(self.auto_rows().map(AutoRow::scope_key));
        let rows: Vec<_> = rows
            .into_iter()
            .filter_map(AutoRow::normalized)
            .filter(|row| {
                row.en != row.zh
                    && !self
                        .lookup(&row.en)
                        .is_some_and(|entry| !entry.zh.is_empty())
                    && used.insert(row.scope_key())
            })
            .collect();
        if rows.is_empty() {
            return Ok(None);
        }
        let batch = SavedBatch {
            id: Uuid::new_v4().simple().to_string(),
            origin: origin.chars().take(120).collect(),
            created: json!(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
            ),
            rows,
        };
        let summary = self.auto_summary(&batch);
        self.snapshot.auto_batches.push(batch);
        if let Err(error) = self.save(path) {
            self.snapshot.auto_batches.pop();
            return Err(error);
        }
        self.changed();
        Ok(Some(summary))
    }

    pub fn undo_auto_batch(&mut self, path: &Path, batch_id: &str) -> Result<usize> {
        let Some(index) = self
            .snapshot
            .auto_batches
            .iter()
            .position(|batch| batch.id == batch_id)
        else {
            return Ok(0);
        };
        let batch = self.snapshot.auto_batches.remove(index);
        if let Err(error) = self.save(path) {
            self.snapshot.auto_batches.insert(index, batch);
            return Err(error);
        }
        self.changed();
        Ok(batch
            .rows
            .iter()
            .filter(|row| {
                !self
                    .snapshot
                    .locked_auto_terms
                    .contains_key(&row.scope_key())
            })
            .count())
    }

    pub fn edit_auto_term(&mut self, path: &Path, batch_id: &str, row: AutoRow) -> Result<bool> {
        let Some(row) = row.normalized() else {
            return Ok(false);
        };
        let key = row.scope_key();
        let exists = self
            .snapshot
            .auto_batches
            .iter()
            .find(|batch| batch.id == batch_id)
            .is_some_and(|batch| batch.rows.iter().any(|row| row.scope_key() == key));
        if !exists {
            return Ok(false);
        }
        self.lock_auto_scope(path, &key, &row.zh)?;
        Ok(true)
    }

    pub fn edit_auto_scope(&mut self, path: &Path, key: &str, zh: &str) -> Result<bool> {
        let zh = zh.trim();
        if !valid_auto_text(zh, 120)
            || !(self.snapshot.locked_auto_terms.contains_key(key)
                || self.auto_rows().any(|row| row.scope_key() == key))
        {
            return Ok(false);
        }
        self.lock_auto_scope(path, key, zh)?;
        Ok(true)
    }

    fn lock_auto_scope(&mut self, path: &Path, key: &str, zh: &str) -> Result<()> {
        let original = self
            .snapshot
            .locked_auto_terms
            .insert(key.to_owned(), zh.to_owned());
        if let Err(error) = self.save(path) {
            match original {
                Some(zh) => {
                    self.snapshot.locked_auto_terms.insert(key.to_owned(), zh);
                }
                None => {
                    self.snapshot.locked_auto_terms.remove(key);
                }
            }
            return Err(error);
        }
        self.changed();
        Ok(())
    }

    pub fn auto_scope_entries(&self) -> BTreeMap<String, (String, bool)> {
        let mut entries: BTreeMap<_, _> = self
            .auto_rows()
            .map(|row| (row.scope_key(), (row.zh.clone(), false)))
            .collect();
        entries.extend(
            self.snapshot
                .locked_auto_terms
                .iter()
                .map(|(key, zh)| (key.clone(), (zh.clone(), true))),
        );
        entries
    }

    pub fn auto_history(&self) -> Vec<AutoBatch> {
        self.snapshot
            .auto_batches
            .iter()
            .rev()
            .map(|batch| self.auto_summary(batch))
            .collect()
    }

    pub fn auto_popup_entries(&self) -> LayerEntries {
        let mut entries: LayerEntries = self
            .auto_rows()
            .filter(|row| row.kind == AutoKind::Enum)
            .map(|row| (row.scope_key(), row.zh.clone()))
            .collect();
        entries.extend(
            self.snapshot
                .locked_auto_terms
                .iter()
                .filter(|(key, _)| key.matches(AUTO_SEPARATOR).count() == 2)
                .map(|(key, zh)| (key.clone(), zh.clone())),
        );
        entries
    }

    pub fn auto_param_entries(&self) -> LayerEntries {
        let mut entries: LayerEntries = self
            .auto_rows()
            .filter(|row| row.kind != AutoKind::Enum && self.lookup(&row.en).is_none())
            .map(|row| (row.scope_key(), row.zh.clone()))
            .collect();
        entries.extend(
            self.snapshot
                .locked_auto_terms
                .iter()
                .filter(|(key, _)| key.starts_with(PARAM_PREFIX))
                .map(|(key, zh)| (key.clone(), zh.clone())),
        );
        entries
    }

    fn auto_rows(&self) -> impl Iterator<Item = &AutoRow> {
        self.snapshot
            .auto_batches
            .iter()
            .flat_map(|batch| batch.rows.iter())
    }

    fn auto_summary(&self, batch: &SavedBatch) -> AutoBatch {
        let rows = batch
            .rows
            .iter()
            .cloned()
            .map(|mut row| {
                let locked = self.snapshot.locked_auto_terms.get(&row.scope_key());
                if let Some(zh) = locked {
                    row.zh.clone_from(zh);
                }
                AutoHistoryRow {
                    row,
                    locked: locked.is_some(),
                }
            })
            .collect();
        AutoBatch {
            id: batch.id.clone(),
            origin: batch.origin.clone(),
            created: batch.created.clone(),
            count: batch.rows.len(),
            rows,
        }
    }

    pub fn snapshot(&self) -> Result<Value> {
        Ok(serde_json::to_value(&self.snapshot)?)
    }

    pub fn from_snapshot(obj: Value) -> Result<Self> {
        let mut obj = match obj {
            Value::Object(obj) => obj,
            _ => return Err(Error::State("词典格式不正确")),
        };
        let mut snapshot = Snapshot {
            builtin: string_entries(obj.shift_remove("builtin")),
            user: string_entries(obj.shift_remove("user")),
            user_locked: string_entries(obj.shift_remove("user_locked")),
            include_packaged_effect_names: obj.get("include_packaged_effect_names")
                != Some(&Value::Bool(false)),
            ..Snapshot::default()
        };
        let popups = obj.shift_remove("scoped_popup_overrides");
        if popups.as_ref().is_some_and(Value::is_object) {
            snapshot.scoped_popup_overrides = Some(string_entries(popups));
        }
        snapshot.locked_auto_terms = string_entries(obj.shift_remove("locked_auto_terms"));
        snapshot
            .locked_auto_terms
            .retain(|key, zh| valid_locked_auto_key(key, zh));
        if let Some(Value::Array(batches)) = obj.shift_remove("auto_batches") {
            snapshot.auto_batches = batches.into_iter().filter_map(parse_auto_batch).collect();
        }
        if let Some(Value::Array(packs)) = obj.shift_remove("packs") {
            snapshot.packs = packs
                .into_iter()
                .map(parse_pack_record)
                .collect::<Result<_>>()?;
        }
        Ok(Self {
            snapshot,
            revision: 1,
            ..Self::default()
        })
    }

    /// Load the authoritative state and reconcile the projection written for older builds.
    pub fn load(path: &Path) -> Result<Self> {
        let absolute = std::path::absolute(path)?;
        let path = absolute.as_path();
        let state_path = state_path(path)?;
        if !state_path.try_exists()? && !path.try_exists()? {
            return Ok(Self {
                disk_stamp: Some((absolute, DiskStamp::from_bytes(None, None))),
                ..Self::default()
            });
        }
        let _lock = store_lock(path)?;
        let state_bytes = read_optional(&state_path)?;
        let projection = read_optional(path);
        let Some(state_bytes) = state_bytes else {
            let projection = projection?;
            let mut store = match &projection {
                Some(bytes) => {
                    let obj: Value = serde_json::from_slice(bytes)?;
                    let extended = EXTENDED_FIELDS.iter().any(|key| obj.get(key).is_some());
                    let mut store = Self::from_snapshot(obj)?;
                    if extended {
                        store.commit_unlocked(
                            path,
                            &state_path,
                            projection.as_deref().map(sha256),
                        )?;
                        return Ok(store);
                    }
                    store
                }
                None => Self::default(),
            };
            store.disk_stamp = Some((absolute, DiskStamp::from_bytes(None, projection.as_deref())));
            return Ok(store);
        };

        let mut state: Map<String, Value> = serde_json::from_slice(&state_bytes)?;
        let valid_state = state.get("schema").and_then(Value::as_str) == Some(STATE_SCHEMA)
            && state.get("revision").is_some_and(Value::is_string)
            && state.contains_key("legacy_before")
            && state.get("dictionary").is_some_and(|obj| {
                complete_legacy(obj) && EXTENDED_FIELDS.iter().all(|key| obj.get(key).is_some())
            });
        if !valid_state {
            return Err(Error::State("词典状态文件格式不正确"));
        }
        let mut dictionary = state
            .shift_remove("dictionary")
            .expect("validated dictionary");
        let revision = state["revision"].as_str().expect("validated revision");
        let projection_hash = projection
            .as_ref()
            .ok()
            .and_then(|projection| projection.as_deref().map(sha256));
        let repair = match &projection {
            Ok(None) => true,
            Ok(Some(_)) if state["legacy_before"].as_str() == projection_hash.as_deref() => true,
            Ok(Some(bytes)) => match serde_json::from_slice::<Value>(bytes) {
                Ok(mut legacy) if complete_legacy(&legacy) => {
                    if legacy.get(PROJECTION_REVISION).is_none_or(Value::is_null) {
                        for key in LEGACY_FIELDS {
                            dictionary[key] = legacy[key].take();
                        }
                        false
                    } else {
                        legacy[PROJECTION_REVISION].as_str() != Some(revision)
                    }
                }
                _ => false,
            },
            Err(_) => false,
        };
        let repaired_hash = if repair {
            write_projection(path, &dictionary, revision).ok()
        } else {
            None
        };
        let mut store = Self::from_snapshot(dictionary)?;
        store.clear_undo = match state.shift_remove("clear_undo") {
            None => ClearUndo::Legacy,
            Some(Value::Null) => ClearUndo::Unavailable,
            Some(obj) => ClearUndo::Snapshot(obj),
        };
        store.disk_stamp = Some((
            absolute,
            DiskStamp {
                state: Some(sha256(&state_bytes)),
                projection: repaired_hash.or(projection_hash),
            },
        ));
        Ok(store)
    }

    /// Atomically commit the dictionary and clear-undo state. `false` means the compatibility
    /// copy was temporarily unavailable and will be rebuilt when the dictionary is next loaded.
    pub fn save(&mut self, path: &Path) -> Result<bool> {
        let absolute = std::path::absolute(path)?;
        let path = absolute.as_path();
        let state_path = state_path(path)?;
        let _lock = store_lock(path)?;
        let current = DiskStamp::from_bytes(
            read_optional(&state_path)?.as_deref(),
            read_optional(path)?.as_deref(),
        );
        if let Some((loaded_path, stamp)) = &self.disk_stamp
            && loaded_path == path
            && *stamp != current
        {
            return Err(Error::ConcurrentUpdate);
        }
        self.commit_unlocked(path, &state_path, current.projection)
    }

    fn commit_unlocked(
        &mut self,
        path: &Path,
        state_path: &Path,
        legacy_before: Option<String>,
    ) -> Result<bool> {
        #[derive(Serialize)]
        struct State<'a> {
            schema: &'static str,
            revision: &'a str,
            legacy_before: &'a Option<String>,
            dictionary: &'a Snapshot,
            #[serde(skip_serializing_if = "Option::is_none")]
            clear_undo: Option<&'a Value>,
        }
        let revision = Uuid::new_v4().simple().to_string();
        let clear_undo = match &self.clear_undo {
            ClearUndo::Legacy => None,
            ClearUndo::Unavailable => Some(&Value::Null),
            ClearUndo::Snapshot(obj) => Some(obj),
        };
        let state = serde_json::to_vec(&State {
            schema: STATE_SCHEMA,
            revision: &revision,
            legacy_before: &legacy_before,
            dictionary: &self.snapshot,
            clear_undo,
        })?;
        atomic_write(state_path, &state)?;
        let projection = write_projection(path, &self.snapshot, &revision).ok();
        let synced = projection.is_some();
        self.disk_stamp = Some((
            path.to_owned(),
            DiskStamp {
                state: Some(sha256(&state)),
                projection: projection.or(legacy_before),
            },
        ));
        Ok(synced)
    }

    pub fn clear_undo_available(&self, legacy_path: &Path) -> bool {
        match self.clear_undo {
            ClearUndo::Legacy => legacy_path.is_file(),
            ClearUndo::Unavailable => false,
            ClearUndo::Snapshot(_) => true,
        }
    }

    pub fn clear_undo_snapshot(&self, legacy_path: &Path) -> Result<Value> {
        let undo = match &self.clear_undo {
            ClearUndo::Legacy => serde_json::from_slice(&fs::read(legacy_path)?)?,
            ClearUndo::Unavailable => return Err(Error::State("没有可恢复的词典备份")),
            ClearUndo::Snapshot(obj) => obj.clone(),
        };
        if !complete_legacy(&undo) {
            return Err(Error::State("备份格式不正确"));
        }
        Ok(undo)
    }

    /// Clear dictionary data after the caller has confirmed native restoration.
    /// Supply managed popup entries read from a legacy sidecar when the snapshot has none.
    pub fn clear(&mut self, path: &Path, legacy_popup: Option<LayerEntries>) -> Result<bool> {
        let mut old = self.snapshot()?;
        if old["scoped_popup_overrides"].is_null()
            && let Some(popup) = legacy_popup
        {
            old["scoped_popup_overrides"] = json!(popup);
        }
        let empty = Snapshot {
            include_packaged_effect_names: false,
            scoped_popup_overrides: Some(LayerEntries::new()),
            ..Snapshot::default()
        };
        self.replace_and_save(path, empty, ClearUndo::Snapshot(old))
    }

    /// Recover the last clear, keeping edits made to the live dictionary after clearing.
    pub fn undo_clear(
        &mut self,
        path: &Path,
        legacy_undo: &Path,
        legacy_popup: Option<LayerEntries>,
    ) -> Result<bool> {
        let mut restored = Self::from_snapshot(self.clear_undo_snapshot(legacy_undo)?)?.snapshot;
        restored.builtin.extend(self.snapshot.builtin.clone());
        restored.user.extend(self.snapshot.user.clone());
        restored
            .user_locked
            .extend(self.snapshot.user_locked.clone());
        restored
            .locked_auto_terms
            .extend(self.snapshot.locked_auto_terms.clone());
        let popup = self
            .snapshot
            .scoped_popup_overrides
            .clone()
            .or(legacy_popup)
            .unwrap_or_default();
        restored
            .scoped_popup_overrides
            .get_or_insert_with(LayerEntries::new)
            .extend(popup);
        for record in &self.snapshot.packs {
            let record = PackRecord {
                info: record.info.clone(),
                data: record.data.clone(),
            };
            merge_by_id(&mut restored.packs, record, |record| &record.info.pack_id);
        }
        for batch in &self.snapshot.auto_batches {
            let batch = SavedBatch {
                id: batch.id.clone(),
                origin: batch.origin.clone(),
                created: batch.created.clone(),
                rows: batch.rows.clone(),
            };
            merge_by_id(&mut restored.auto_batches, batch, |batch| &batch.id);
        }
        self.replace_and_save(path, restored, ClearUndo::Unavailable)
    }

    fn replace_and_save(
        &mut self,
        path: &Path,
        snapshot: Snapshot,
        undo: ClearUndo,
    ) -> Result<bool> {
        let original = std::mem::replace(&mut self.snapshot, snapshot);
        let original_undo = std::mem::replace(&mut self.clear_undo, undo);
        match self.save(path) {
            Ok(synced) => {
                self.changed();
                Ok(synced)
            }
            Err(error) => {
                self.snapshot = original;
                self.clear_undo = original_undo;
                Err(error)
            }
        }
    }
}

fn overlay(
    resolved: &mut BTreeMap<String, Resolution>,
    entries: &LayerEntries,
    layer: Layer,
    priority: i64,
) {
    for (key, zh) in entries {
        resolved.insert(
            key.clone(),
            Resolution {
                key: key.clone(),
                zh: zh.clone(),
                layer,
                priority,
                locked: layer == Layer::UserLocked,
                note: String::new(),
            },
        );
    }
}

fn state_path(path: &Path) -> Result<PathBuf> {
    let mut name = path
        .file_stem()
        .ok_or(Error::State("未指定词典文件名"))?
        .to_os_string();
    name.push("-state.json");
    Ok(path.with_file_name(name))
}

fn store_lock(path: &Path) -> Result<File> {
    fs::create_dir_all(parent_directory(path))?;
    // Keep a separate lock file so replacing the dictionary never invalidates a lock.
    let mut name = path
        .file_name()
        .ok_or(Error::State("未指定词典文件名"))?
        .to_os_string();
    name.push(".lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_file_name(name))?;
    lock.lock()?;
    Ok(lock)
}

fn write_projection(path: &Path, dictionary: &impl Serialize, revision: &str) -> Result<String> {
    #[derive(Serialize)]
    struct Projection<'a, T> {
        #[serde(flatten)]
        dictionary: &'a T,
        #[serde(rename = "_aeloc_state_revision")]
        revision: &'a str,
    }
    let bytes = serde_json::to_vec(&Projection {
        dictionary,
        revision,
    })?;
    atomic_write(path, &bytes)?;
    Ok(sha256(&bytes))
}

fn complete_legacy(obj: &Value) -> bool {
    obj.get("schema").and_then(Value::as_str) == Some(SCHEMA)
        && ["builtin", "user", "user_locked"]
            .iter()
            .all(|key| obj.get(key).is_some_and(Value::is_object))
        && obj
            .get("packs")
            .and_then(Value::as_array)
            .is_some_and(|packs| {
                packs
                    .iter()
                    .all(|pack| pack.get("id").is_some_and(Value::is_string))
            })
}

fn string_entries(value: Option<Value>) -> LayerEntries {
    let Some(Value::Object(map)) = value else {
        return LayerEntries::new();
    };
    map.into_iter()
        .filter_map(|(key, value)| match value {
            Value::String(zh) => Some((key, zh)),
            _ => None,
        })
        .collect()
}

fn string_field(obj: &Map<String, Value>, key: &str, default: &str) -> String {
    match obj.get(key) {
        None => default.into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(value) => value.to_string(),
    }
}

fn integer_value(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(bool) => Some(i64::from(*bool)),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|n| n as i64)),
        _ => None,
    }
}

fn parse_pack_record(value: Value) -> Result<PackRecord> {
    let Value::Object(mut pack) = value else {
        return Err(Error::State("词典包记录格式不正确"));
    };
    let pack_id = pack
        .get("id")
        .and_then(Value::as_str)
        .ok_or(Error::State("词典包记录缺少标识"))?
        .to_owned();
    let info = PackInfo {
        pack_id,
        name: string_field(&pack, "name", ""),
        version: string_field(&pack, "version", ""),
        author: string_field(&pack, "author", ""),
        license: string_field(&pack, "license", ""),
        entries: pack
            .get("entries")
            .and_then(integer_value)
            .and_then(|n| n.try_into().ok())
            .unwrap_or(0),
        glossary: pack
            .get("glossary")
            .and_then(integer_value)
            .and_then(|n| n.try_into().ok())
            .unwrap_or(0),
        signed: pack.get("signed").is_some_and(truthy),
        verify_msg: string_field(&pack, "verify_msg", ""),
        enabled: pack.get("enabled").is_none_or(truthy),
        order: pack.get("order").and_then(integer_value).unwrap_or(0),
    };
    let data = match pack.shift_remove("data") {
        Some(Value::Object(data)) => data,
        _ => Map::new(),
    };
    Ok(PackRecord { info, data })
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn parse_auto_batch(value: Value) -> Option<SavedBatch> {
    let Value::Object(mut batch) = value else {
        return None;
    };
    let id = batch.get("id")?.as_str()?.to_owned();
    let Some(Value::Array(rows)) = batch.shift_remove("rows") else {
        return None;
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|value| serde_json::from_value::<AutoRow>(value).ok())
        .filter_map(AutoRow::normalized)
        .collect();
    if rows.is_empty() {
        return None;
    }
    let origin = string_field(&batch, "origin", "")
        .chars()
        .take(120)
        .collect();
    Some(SavedBatch {
        id,
        origin,
        created: batch.shift_remove("created").unwrap_or_else(|| json!(0)),
        rows,
    })
}

fn merge_by_id<T>(items: &mut Vec<T>, item: T, identifier: impl Fn(&T) -> &str) {
    if let Some(existing) = items
        .iter_mut()
        .find(|existing| identifier(existing) == identifier(&item))
    {
        *existing = item;
    } else {
        items.push(item);
    }
}
