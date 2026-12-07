//! Lifecycle owner for Rust typed popup definitions.
//!
//! The session owns the scan, translation, write and restore sequence. It is
//! deliberately independent of Frida: `guard-host` supplies the attached AE
//! identity, and `NativeBackend` performs the byte-level operations. A fake
//! backend drives the same state machine in tests without opening AE.

#![cfg(windows)]

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    time::Instant,
};

use aelocalizer_popup_scan::DiscoveryState;
use aelocalizer_popup_write::RecordIdentity;
use serde::Serialize;
use serde_json::{Value, json};

pub mod agent;
pub mod backend;
pub mod baseline;

pub use aelocalizer_popup_write::Mapping;
pub use agent::{
    AgentPopupBackend, POPUP_AGENT_EXTENSION, POPUP_AGENT_PROTOCOL, POPUP_FIELD_OFFSET, PopupRpc,
    PopupRpcSlot, SharedPopupRpc, rpc_slot,
};
pub use backend::{
    BackendRecord, KnownScan, NativeBackend, PopupBackend, ScanMeta, SessionError, Target,
};
pub use baseline::{BASELINE_RELATIVE, BaselineEntry, BaselineStore};

pub type Result<T> = std::result::Result<T, SessionError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Idle,
    Applied,
    Off,
    FailedRestored,
    FailedRestoreRequired,
    Closed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Applied => "applied",
            Self::Off => "off",
            Self::FailedRestored => "failed-restored",
            Self::FailedRestoreRequired => "failed-restore-required",
            Self::Closed => "closed",
        }
    }

    pub fn blocks_on(self) -> bool {
        self == Self::FailedRestoreRequired
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub scanned: usize,
    pub translated: usize,
    pub changed: usize,
    pub already: usize,
    pub skipped: usize,
    pub written: usize,
    pub restored: usize,
    pub reasons: BTreeMap<String, u32>,
}

impl Summary {
    fn reason(&mut self, reason: &str) {
        *self.reasons.entry(reason.to_owned()).or_insert(0) += 1;
    }
}

pub trait Translator {
    fn key(&self) -> String;
    fn translate(&self, original: &[u8], effect: &str, parameter: &str) -> Result<Vec<u8>>;
    fn translate_with_encoding(
        &self,
        original: &[u8],
        effect: &str,
        parameter: &str,
        _encoding: &str,
    ) -> Result<Vec<u8>> {
        self.translate(original, effect, parameter)
    }
}

impl Translator for Mapping {
    fn key(&self) -> String {
        format!(
            "{}|{}",
            self.base_sha256,
            self.scoped_sha256.as_deref().unwrap_or("")
        )
    }

    fn translate(&self, original: &[u8], effect: &str, parameter: &str) -> Result<Vec<u8>> {
        Ok(Mapping::translate(self, original, effect, parameter)?.bytes)
    }

    fn translate_with_encoding(
        &self,
        original: &[u8],
        effect: &str,
        parameter: &str,
        encoding: &str,
    ) -> Result<Vec<u8>> {
        Ok(Mapping::translate_with_encoding(self, original, effect, parameter, encoding)?.bytes)
    }
}

struct Record {
    identity: RecordIdentity,
    original: Vec<u8>,
    original_capacity: Vec<u8>,
    target: Option<Vec<u8>>,
    written: bool,
    /// Recovery after a lost session requires known original or translated bytes.
    /// Cleared after the original is verified in the same owner's buffer.
    recovery: bool,
    baseline_key: String,
    baseline: BaselineEntry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CapturedPopupDefinition {
    pub effect: String,
    pub parameter: String,
    pub options: Vec<String>,
    pub encoding: String,
    pub capacity: u64,
    pub display_only: bool,
}

pub struct PopupSession {
    target: Target,
    backend: Box<dyn PopupBackend>,
    records: Vec<Record>,
    phase: Phase,
    error: String,
    mapping_key: String,
    summary: Summary,
    timings_us: BTreeMap<&'static str, u128>,
    store: Option<BaselineStore>,
    live_baseline: BTreeMap<u64, BaselineEntry>,
    scan_meta: ScanMeta,
    baseline_error: String,
    recovered: bool,
    recovery_scan_pending: bool,
    reuse_on: bool,
    background_discovery_pending: bool,
    background_scan_error: String,
}

impl PopupSession {
    pub fn native(target: Target, data_root: impl Into<PathBuf>) -> Self {
        let data_root = data_root.into();
        let backend_target = target.clone();
        Self::with_backend_and_store(
            target,
            Box::new(NativeBackend::new(backend_target, data_root.clone())),
            Some(data_root),
        )
    }

    /// Agent-backed session: real reads/writes use RPC on the guard's verified
    /// Frida script; scanning remains read-only.
    pub fn agent(target: Target, data_root: impl Into<PathBuf>, rpc: PopupRpcSlot) -> Self {
        let data_root = data_root.into();
        let backend_target = target.clone();
        Self::with_backend_and_store(
            target,
            Box::new(AgentPopupBackend::new(
                backend_target,
                data_root.clone(),
                rpc,
            )),
            Some(data_root),
        )
    }

    pub fn with_backend(target: Target, backend: Box<dyn PopupBackend>) -> Self {
        Self::with_backend_and_store(target, backend, None)
    }

    pub fn with_backend_and_store(
        target: Target,
        backend: Box<dyn PopupBackend>,
        data_root: Option<PathBuf>,
    ) -> Self {
        Self {
            target,
            backend,
            records: Vec::new(),
            phase: Phase::Idle,
            error: String::new(),
            mapping_key: String::new(),
            summary: Summary::default(),
            timings_us: BTreeMap::new(),
            store: data_root.map(|root| BaselineStore::load(&root)),
            live_baseline: BTreeMap::new(),
            scan_meta: ScanMeta::default(),
            baseline_error: String::new(),
            recovered: false,
            recovery_scan_pending: false,
            reuse_on: false,
            background_discovery_pending: false,
            background_scan_error: String::new(),
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    pub fn prepare_scan(&mut self) {
        self.backend.prepare_scan();
    }

    pub fn prepare_known_scan(&mut self, discovery: &DiscoveryState, visible_streams: &[u64]) {
        if self.phase == Phase::Off && self.reuse_on {
            self.backend.prepare_known_scan(discovery, visible_streams);
        }
    }

    pub fn cancel_prepared_known_scan(&mut self) {
        self.backend.cancel_prepared_known_scan();
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    pub fn needs_restore(&self) -> bool {
        self.written_count() > 0
            || self.records.iter().any(|record| record.recovery)
            || self.phase == Phase::FailedRestoreRequired
            || self.recovery_scan_pending
    }

    pub fn background_discovery_pending(&self) -> bool {
        self.background_discovery_pending
    }

    pub fn scan(&mut self) -> Result<usize> {
        if matches!(self.phase, Phase::Applied | Phase::FailedRestoreRequired) {
            return Err(SessionError::Message(format!(
                "popup session phase={} 不允许重新扫描",
                self.phase.as_str()
            )));
        }
        let records = self.backend.scan(&self.target)?;
        self.adopt_scan(records)
    }

    fn adopt_scan(&mut self, records: Vec<BackendRecord>) -> Result<usize> {
        self.scan_meta = self.backend.scan_meta();
        self.records = self.build_records(records)?;
        self.live_baseline = self
            .records
            .iter()
            .map(|record| (record.identity.pointer, record.baseline.clone()))
            .collect();
        self.recovery_scan_pending = false;
        self.phase = Phase::Off;
        self.error.clear();
        self.mapping_key.clear();
        self.summary = Summary {
            scanned: self.records.len(),
            ..Summary::default()
        };
        Ok(self.records.len())
    }

    fn build_records(&mut self, records: Vec<BackendRecord>) -> Result<Vec<Record>> {
        let identity = self.scan_meta.identity.clone();
        let mut built = Vec::with_capacity(records.len());
        for record in records {
            let mut owner = record.identity;
            let current = record.original;
            let mut original_capacity = record.original_capacity;
            let pointer = owner.pointer;
            let legacy_key =
                baseline::baseline_key(&identity, &owner.effect_match_name, &owner.match_name);
            // A parameter name can occur in several live definitions. Keep a
            // separate entry for each owner and AE process creation time.
            let key = format!(
                "{legacy_key}|{}|{}|{:x}|{pointer:x}",
                self.target.pid, self.target.creation_time, owner.address
            );
            let matches =
                |entry: &&BaselineEntry| entry.matches_owner(&owner) && entry.covers(&current);
            let same_process = self
                .live_baseline
                .get(&pointer)
                .filter(matches)
                .or_else(|| {
                    self.store
                        .as_ref()
                        .and_then(|store| store.get(&key))
                        .filter(matches)
                });
            let legacy = self
                .store
                .as_ref()
                .and_then(|store| store.get(&legacy_key))
                .filter(matches);
            let original = same_process
                .or(legacy)
                .and_then(BaselineEntry::original)
                .unwrap_or_else(|| current.clone());
            let recovering = original != current;
            if recovering {
                if self.phase != Phase::Applied {
                    self.recovery_scan_pending = true;
                }
                // After a shorter translation, scanning measures the shorter
                // C string. Reuse the original capacity only for the same
                // process and full live owner, then verify the expected bytes.
                if let Some(saved) = same_process {
                    owner.capacity = owner.capacity.max(saved.capacity);
                }
                if owner.capacity != original_capacity.len() as u64 {
                    original_capacity = self.backend.read(&owner)?;
                }
                if original.len() >= original_capacity.len()
                    || original_capacity.len() as u64 != owner.capacity
                    || !contains_raw(&original_capacity, &current)
                {
                    return Err(SessionError::Message(format!(
                        "{}@0x{:X} 无法验证原文恢复容量",
                        owner.match_name, owner.address
                    )));
                }
                original_capacity[..original.len()].copy_from_slice(&original);
                original_capacity[original.len()] = 0;
            }
            let entry = BaselineEntry {
                raw: hex::encode(&original),
                last: if recovering {
                    hex::encode(&current)
                } else {
                    String::new()
                },
                capacity: owner.capacity,
                address: owner.address,
                guid: owner.guid.clone(),
                parent: owner.parent,
                pointer,
            };
            built.push(Record {
                identity: owner,
                original,
                original_capacity,
                target: recovering.then_some(current),
                written: false,
                recovery: recovering,
                baseline_key: key,
                baseline: entry,
            });
        }
        Ok(built)
    }

    pub fn apply_on(&mut self, translator: &dyn Translator) -> Result<Summary> {
        self.apply_on_with_discovery(translator, &DiscoveryState::default(), &[], false)
    }

    pub fn apply_on_with_discovery(
        &mut self,
        translator: &dyn Translator,
        discovery: &DiscoveryState,
        visible_streams: &[u64],
        extend: bool,
    ) -> Result<Summary> {
        if self.phase.blocks_on() {
            return Err(SessionError::Message(format!(
                "popup session phase={}，禁止再次开启: {}",
                self.phase.as_str(),
                self.error
            )));
        }
        if self.phase == Phase::Applied {
            if self.mapping_key == translator.key() {
                if extend {
                    self.extend_on(translator, discovery, visible_streams)?;
                }
                self.verify_applied()?;
                return Ok(self.summary.clone());
            }
            self.restore()?;
        }
        if !matches!(self.phase, Phase::Idle | Phase::Off | Phase::FailedRestored) {
            return Err(SessionError::Message(format!(
                "popup session phase={} 不允许开启",
                self.phase.as_str()
            )));
        }
        self.timings_us.clear();
        let stage = Instant::now();
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
        let known = if std::mem::take(&mut self.reuse_on) {
            // A stale snapshot is discarded before the full scan fallback.
            self.backend
                .scan_known(&self.target, discovery, visible_streams)
                .unwrap_or(None)
        } else {
            None
        };
        if let Some(known) = known {
            self.adopt_scan(known.records)?;
            self.background_discovery_pending = true;
        } else {
            self.scan()?;
        }
        self.timings_us
            .insert("scan_us", stage.elapsed().as_micros());
        if self.records.iter().any(|record| record.recovery) {
            self.restore()?;
        }
        self.mapping_key = translator.key();
        self.summary.scanned = self.records.len();
        self.apply_records(translator, 0)
    }

    fn extend_on(
        &mut self,
        translator: &dyn Translator,
        discovery: &DiscoveryState,
        visible_streams: &[u64],
    ) -> Result<()> {
        let known = match self
            .backend
            .scan_known(&self.target, discovery, visible_streams)
        {
            Ok(Some(known)) => known,
            result => {
                // An incomplete discovery snapshot cannot supply new writes.
                // Existing translated owners still go through the regular verification.
                self.background_discovery_pending = true;
                self.background_scan_error = match result {
                    Err(error) => error.to_string(),
                    _ => "popup-discovery-cache-unavailable".to_owned(),
                };
                return Ok(());
            }
        };
        self.background_scan_error.clear();
        let mut previous = BTreeMap::new();
        for (index, record) in self.records.iter().enumerate() {
            previous.insert(record.identity.pointer, index);
        }
        let added: Vec<_> = known
            .records
            .into_iter()
            .filter(|new| {
                let Some(index) = previous.get(&new.identity.pointer) else {
                    return true;
                };
                let old = &self.records[*index];
                !old.written
                    && !old.recovery
                    && (!old.baseline.matches_owner(&new.identity)
                        || old.identity.effect_match_name != new.identity.effect_match_name
                        || old.identity.match_name != new.identity.match_name
                        || old.original != new.original)
            })
            .collect();
        let built = self.build_records(added)?;
        // A newly discovered alias blocks future writes. Restore our earlier write
        // only while its original owner and last translated bytes still match.
        let mut restored_alias = false;
        for pointer in known.conflicting_pointers {
            if let Some(&index) = previous.get(&pointer)
                && self.records[index].written
            {
                match self.restore_record(index, false) {
                    Ok(restored) => {
                        restored_alias = true;
                        self.summary.restored += usize::from(restored);
                    }
                    Err(error) => {
                        self.records[index].recovery = true;
                        self.phase = Phase::FailedRestoreRequired;
                        self.error = format!("popup alias 0x{pointer:X} 恢复失败: {error}");
                        return Err(SessionError::Message(self.error.clone()));
                    }
                }
            }
        }
        let replaced: HashSet<_> = built.iter().map(|record| record.identity.pointer).collect();
        self.records
            .retain(|record| !replaced.contains(&record.identity.pointer));
        let start = self.records.len();
        self.records.extend(built);
        let previous_summary = self.summary.clone();
        self.summary.scanned = self.records.len();
        for index in start..self.records.len() {
            if self.records[index].recovery
                && let Err(error) = self.restore_record(index, false)
            {
                return self
                    .fail_and_recover(format!("popup 新记录恢复失败: {error}"))
                    .map(|_| ());
            }
        }
        if start != self.records.len() {
            if let Err(error) = self.apply_records(translator, start) {
                // Failures before the first write leave the existing session applied.
                // Drop uncommitted rows so a later refresh can retry them.
                if self.phase == Phase::Applied {
                    for record in self.records.drain(start..) {
                        self.live_baseline.remove(&record.identity.pointer);
                    }
                    self.summary = previous_summary;
                }
                return Err(error);
            }
        } else if restored_alias {
            self.persist_baseline()?;
        }
        self.scan_meta = self.backend.scan_meta();
        self.background_discovery_pending = discovery.is_pending();
        Ok(())
    }

    fn apply_records(&mut self, translator: &dyn Translator, start: usize) -> Result<Summary> {
        let encoding = self.scan_meta.diagnostics["encoding"]
            .as_str()
            .unwrap_or("");
        let stage = Instant::now();
        for index in start..self.records.len() {
            self.records[index].target = None;
            let original = self.records[index].original.clone();
            let effect = self.records[index].identity.effect_match_name.clone();
            let parameter = self.records[index].identity.match_name.clone();
            let translated = match translator
                .translate_with_encoding(&original, &effect, &parameter, encoding)
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    if error.to_string().contains("ACP") {
                        return Err(error);
                    }
                    self.summary.skipped += 1;
                    self.summary.reason("translation");
                    continue;
                }
            };
            if translated == original {
                self.summary.skipped += 1;
                self.summary.reason("unchanged-no-translation");
                continue;
            }
            if translated.len() + 1 > self.records[index].identity.capacity as usize {
                self.summary.skipped += 1;
                self.summary.reason("capacity");
                continue;
            }
            self.records[index].target = Some(translated);
            self.summary.translated += 1;
        }

        self.timings_us
            .insert("mapping_us", stage.elapsed().as_micros());
        let stage = Instant::now();
        let pending: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .skip(start)
            .filter(|(_, record)| record.target.is_some())
            .map(|(index, _)| index)
            .collect();
        // Persist the old and intended bytes before any live write. A guard
        // killed partway through the batch can then identify completed writes.
        for &index in &pending {
            let target = self.records[index].target.clone().expect("pending target");
            self.mark_last(index, &target);
        }
        self.persist_baseline()?;
        self.timings_us
            .insert("save_baseline_us", stage.elapsed().as_micros());
        let identities: Vec<RecordIdentity> = pending
            .iter()
            .map(|index| self.records[*index].identity.clone())
            .collect();
        let stage = Instant::now();
        let mut snapshots = match self.backend.read_many(&identities) {
            Ok(snapshots) => snapshots.into_iter(),
            Err(error) => {
                let detail = pending
                    .first()
                    .map(|index| {
                        format!(
                            "{}@0x{:X}",
                            self.records[*index].identity.match_name,
                            self.records[*index].identity.address
                        )
                    })
                    .unwrap_or_else(|| "popup".into());
                if self.written_count() == 0 {
                    return Err(error);
                }
                return self.fail_and_recover(format!("{detail} 读取失败: {error}"));
            }
        };
        self.timings_us
            .insert("check_before_write_us", stage.elapsed().as_micros());
        let stage = Instant::now();
        for index in pending {
            let Some(target) = self.records[index].target.clone() else {
                continue;
            };
            let identity = self.records[index].identity.clone();
            let original = self.records[index].original.clone();
            let current = snapshots.next().unwrap_or_default();
            if contains_raw(&current, &target) {
                self.records[index].written = true;
                self.records[index].recovery = false;
                self.summary.already += 1;
                continue;
            }
            if !contains_raw(&current, &original) {
                self.summary.skipped += 1;
                self.summary.reason("external-change");
                continue;
            }
            // Mark before the write so a partial write is included in recovery.
            self.records[index].written = true;
            if let Err(error) = self.backend.write(&identity, &original, &target) {
                return self.fail_and_recover(format!(
                    "{}@0x{:X} 写入失败: {error}",
                    identity.match_name, identity.address
                ));
            }
            self.records[index].recovery = false;
            self.summary.changed += 1;
            self.summary.written += 1;
        }

        self.timings_us
            .insert("apply_writes_us", stage.elapsed().as_micros());
        self.phase = Phase::Applied;
        self.error.clear();
        Ok(self.summary.clone())
    }

    fn mark_last(&mut self, index: usize, bytes: &[u8]) {
        let pointer = self.records[index].identity.pointer;
        let entry = &mut self.records[index].baseline;
        entry.last = hex::encode(bytes);
        let entry = entry.clone();
        self.live_baseline.insert(pointer, entry);
    }

    fn persist_baseline(&mut self) -> Result<()> {
        let Some(store) = self.store.as_mut() else {
            return Ok(());
        };
        for record in &self.records {
            let entry = &record.baseline;
            if entry.last.is_empty() || entry.raw == entry.last {
                store.remove(&record.baseline_key);
            } else {
                store.insert(record.baseline_key.clone(), entry.clone());
            }
        }
        if let Err(error) = store.save() {
            self.baseline_error = format!("baseline-save:{error}");
            return Err(SessionError::Message(self.baseline_error.clone()));
        }
        self.baseline_error.clear();
        Ok(())
    }

    fn verify_applied(&mut self) -> Result<()> {
        let pending: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| record.written)
            .map(|(index, _)| index)
            .collect();
        for index in &pending {
            if self.records[*index].target.is_none() {
                let name = self.records[*index].identity.match_name.clone();
                return self
                    .fail_and_recover(format!("{name} 已标记写入但没有目标字节"))
                    .map(|_| ());
            }
        }
        let identities: Vec<RecordIdentity> = pending
            .iter()
            .map(|index| self.records[*index].identity.clone())
            .collect();
        let mut snapshots = match self.backend.read_many(&identities) {
            Ok(snapshots) => snapshots.into_iter(),
            Err(error) => {
                let detail = pending
                    .first()
                    .map(|index| {
                        format!(
                            "{}@0x{:X}",
                            self.records[*index].identity.match_name,
                            self.records[*index].identity.address
                        )
                    })
                    .unwrap_or_else(|| "popup".into());
                return self
                    .fail_and_recover(format!("{detail} 回读失败: {error}"))
                    .map(|_| ());
            }
        };
        for index in pending {
            let target = self.records[index]
                .target
                .clone()
                .expect("checked before batch read");
            let identity = self.records[index].identity.clone();
            let original = self.records[index].original.clone();
            let current = snapshots.next().unwrap_or_default();
            if contains_raw(&current, &target) {
                continue;
            }
            if contains_raw(&current, &original) {
                if let Err(error) = self.backend.write(&identity, &original, &target) {
                    return self
                        .fail_and_recover(format!(
                            "{}@0x{:X} 重新写入失败: {error}",
                            identity.match_name, identity.address
                        ))
                        .map(|_| ());
                }
                self.summary.changed += 1;
                self.summary.written += 1;
                continue;
            }
            return self
                .fail_and_recover(format!(
                    "{}@0x{:X} 当前字节既不是目标也不是原文",
                    identity.match_name, identity.address
                ))
                .map(|_| ());
        }
        Ok(())
    }

    pub fn restore(&mut self) -> Result<Summary> {
        let stage = Instant::now();
        self.cancel_prepared_known_scan();
        let reusable = self.phase == Phase::Applied || self.reuse_on;
        self.reuse_on = false;
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
        if self.phase == Phase::Idle {
            self.backend.invalidate_scan_cache();
        }
        if self.recovery_scan_pending
            || (self.records.is_empty()
                && !self.recovered
                && !self
                    .store
                    .as_mut()
                    .is_some_and(BaselineStore::confirms_empty))
        {
            // A guard restarted while mode=off still adopts text written by a
            // previous session, but only when the persisted owner+bytes prove
            // it is the same live definition. Live writes persist this file first.
            self.scan()?;
        }
        self.recovered = true;
        let allow_unknown = self.phase == Phase::FailedRestoreRequired;
        let mut restored = 0usize;
        for index in 0..self.records.len() {
            if !self.records[index].written && !self.records[index].recovery {
                continue;
            }
            let allow_unknown = allow_unknown || self.records[index].recovery;
            match self.restore_record(index, allow_unknown) {
                Ok(did_restore) => {
                    if did_restore {
                        restored += 1;
                    }
                }
                Err(error) => {
                    self.phase = Phase::FailedRestoreRequired;
                    self.error = format!(
                        "{}@0x{:X} 恢复失败: {error}",
                        self.records[index].identity.match_name,
                        self.records[index].identity.address
                    );
                    return Err(SessionError::Message(self.error.clone()));
                }
            }
        }
        self.summary.restored += restored;
        if !self.records.is_empty() {
            let _ = self.persist_baseline();
        }
        self.timings_us
            .insert("restore_us", stage.elapsed().as_micros());
        self.phase = Phase::Off;
        self.error.clear();
        self.mapping_key.clear();
        self.reuse_on = reusable;
        Ok(self.summary.clone())
    }

    fn restore_record(&mut self, index: usize, allow_unknown: bool) -> Result<bool> {
        let identity = self.records[index].identity.clone();
        let original = self.records[index].original.clone();
        let original_capacity = self.records[index].original_capacity.clone();
        let Some(target) = self.records[index].target.clone() else {
            return Err(SessionError::Message("记录缺少目标字节".into()));
        };
        let current = self.backend.read(&identity)?;
        if contains_raw(&current, &original) {
            self.records[index].written = false;
            self.records[index].recovery = false;
            self.mark_last(index, &original);
            return Ok(false);
        }
        let expected = contains_raw(&current, &target).then_some(target.as_slice());
        if expected.is_none() && (!allow_unknown || self.records[index].recovery) {
            return Err(SessionError::Message(
                "当前字节既不是目标也不是原文，拒绝覆盖".into(),
            ));
        }
        self.backend
            .restore(&identity, expected, &original, &original_capacity)?;
        self.records[index].written = false;
        self.records[index].recovery = false;
        self.mark_last(index, &original);
        Ok(true)
    }

    fn fail_and_recover(&mut self, reason: String) -> Result<Summary> {
        let mut failures = Vec::new();
        for index in 0..self.records.len() {
            if !self.records[index].written && !self.records[index].recovery {
                continue;
            }
            if let Err(error) = self.restore_record(index, true) {
                failures.push(format!(
                    "{}@0x{:X}: {error}",
                    self.records[index].identity.match_name, self.records[index].identity.address
                ));
            }
        }
        if failures.is_empty() {
            self.phase = Phase::FailedRestored;
            self.error = format!("{reason}；已安全恢复原文");
        } else {
            self.phase = Phase::FailedRestoreRequired;
            self.error = format!("{reason}；安全恢复失败: {}", failures.join("; "));
        }
        Err(SessionError::Message(self.error.clone()))
    }

    pub fn close(&mut self) -> bool {
        if self.phase == Phase::Closed && !self.needs_restore() {
            return true;
        }
        if self.needs_restore() && self.restore().is_err() {
            return false;
        }
        self.phase = Phase::Closed;
        self.backend.invalidate_scan_cache();
        self.reuse_on = false;
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
        true
    }

    pub fn session_lost(&mut self, host_alive: bool) -> bool {
        if !host_alive {
            self.abandon();
            return true;
        }
        self.backend.invalidate_scan_cache();
        self.reuse_on = false;
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
        if !self.needs_restore() {
            self.phase = Phase::Off;
            return true;
        }
        // Once the connection is lost, any attempted write is recoverable
        // only while the verified owner holds its original or translated text.
        for record in &mut self.records {
            record.recovery |= record.written;
        }
        let restored = self.restore().is_ok();
        self.reuse_on = false;
        restored
    }

    pub fn abandon(&mut self) {
        // A confirmed process exit releases the live buffers and only its
        // PID/creation-time records. Legacy and other owners remain recoverable.
        if let Some(store) = self.store.as_mut()
            && let Err(error) = store.discard_exited(self.target.pid, self.target.creation_time)
        {
            self.baseline_error = format!("baseline-discard-exited:{error}");
            eprintln!("{}", self.baseline_error);
        }
        for record in &mut self.records {
            record.written = false;
        }
        self.records.clear();
        self.live_baseline.clear();
        self.phase = Phase::Closed;
        self.error = "target-exited".into();
        self.mapping_key.clear();
        self.recovered = false;
        self.recovery_scan_pending = false;
        self.backend.invalidate_scan_cache();
        self.reuse_on = false;
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
    }

    pub fn rebind(&mut self, target: Target) -> Result<()> {
        if target == self.target {
            if self.phase == Phase::Closed && !self.needs_restore() {
                self.phase = Phase::Idle;
                self.error.clear();
            }
            return Ok(());
        }
        if self.needs_restore() && self.restore().is_err() {
            return Err(SessionError::Message(self.error.clone()));
        }
        self.target = target;
        self.records.clear();
        self.live_baseline.clear();
        self.phase = Phase::Idle;
        self.error.clear();
        self.mapping_key.clear();
        self.summary = Summary::default();
        self.recovered = false;
        self.recovery_scan_pending = false;
        self.backend.invalidate_scan_cache();
        self.reuse_on = false;
        self.background_discovery_pending = false;
        self.background_scan_error.clear();
        Ok(())
    }

    pub fn diagnostics(&self) -> Value {
        let written = self.written_count();
        let recovery = self.records.iter().filter(|record| record.recovery).count();
        json!({
            "backend": self.backend.kind(),
            "phase": self.phase.as_str(),
            "target": {
                "pid": self.target.pid,
                "creation_time": self.target.creation_time,
                "image": self.target.image,
            },
            "records": self.records.len(),
            "written": written,
            "recovery": recovery,
            "changed": self.summary.changed,
            "already": self.summary.already,
            "skipped": self.summary.skipped,
            "reasons": self.summary.reasons,
            "restore_pending": self.needs_restore(),
            "background_discovery_pending": self.background_discovery_pending,
            "background_scan_error": self.background_scan_error,
            "baseline": {
                "entries": self.store.as_ref().map_or(0, BaselineStore::len),
                "error": self.baseline_error,
            },
            "scan": self.scan_meta.diagnostics,
            "timings_us": self.timings_us,
            "error": self.error,
        })
    }

    /// Publish copies of the original definitions retained by the verified scan.
    pub fn capture_definitions(&self) -> Vec<CapturedPopupDefinition> {
        let Some(encoding) = self.scan_meta.diagnostics["encoding"].as_str() else {
            return Vec::new();
        };
        let mut definitions = BTreeMap::new();
        for record in &self.records {
            let owner = &record.identity;
            if owner.effect_match_name.is_empty() || owner.match_name.is_empty() {
                continue;
            }
            let decoded = match encoding {
                "gbk" | "mbcs" => encoding_rs::GBK
                    .decode_without_bom_handling_and_without_replacement(&record.original),
                "utf8" | "utf-8" => std::str::from_utf8(&record.original).ok().map(Into::into),
                _ => None,
            };
            let Some(decoded) = decoded.filter(|text| text.contains('|')) else {
                continue;
            };
            let key = (
                owner.effect_match_name.clone(),
                owner.match_name.clone(),
                decoded.split('|').map(str::to_owned).collect(),
            );
            if let Some(capacity) = definitions.get_mut(&key) {
                *capacity = owner.capacity.min(*capacity);
            } else if definitions.len() < 1024 {
                definitions.insert(key, owner.capacity);
            }
        }
        definitions
            .into_iter()
            .map(
                |((effect, parameter, options), capacity)| CapturedPopupDefinition {
                    effect,
                    parameter,
                    options,
                    encoding: encoding.to_owned(),
                    capacity,
                    display_only: false,
                },
            )
            .collect()
    }

    fn written_count(&self) -> usize {
        self.records.iter().filter(|record| record.written).count()
    }
}

fn contains_raw(capacity: &[u8], raw: &[u8]) -> bool {
    !raw.is_empty() && capacity.starts_with(raw) && capacity.get(raw.len()) == Some(&0)
}
