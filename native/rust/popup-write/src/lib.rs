//! E3.7b controlled single-record write/restore.
//!
//! This crate is a verification tool, not the production language backend.
//! It selects exactly one `TDB_DynamicEnglishDisplayName` record found by the
//! E3.7a scanner, translates it with the formal Python dictionary semantics,
//! checks capacity and page ownership, writes in place, and restores the saved
//! original bytes. It never writes more than one record per `on` operation.

#![cfg(windows)]

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use aelocalizer_popup_scan::{PopupRecord, ScanResult, scan};
use encoding_rs::GBK;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub mod host;

use host::{
    MEM_COMMIT, MEM_PRIVATE, PAGE_GUARD, PAGE_READWRITE, Process, Region, WriteAttempt, WriteResult,
};

const POPUP_FIELD_OFFSET: u64 = 0x70;
const MAX_CAPACITY: usize = 65536;
const STATE_SCHEMA: &str = "aeloc-e37b-popup-write-state/1";
const PLAN_SCHEMA: &str = "aeloc-e37b-translation-plan/1";
const SUPPORTED_ACP: u32 = 936;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Scan(#[from] aelocalizer_popup_scan::ScanError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Hex(#[from] hex::FromHexError),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Injectable memory surface used by the E3.7b-F fault harness.
///
/// Production uses `Process`; tests use an isolated buffer and a scripted
/// write schedule. The state machine must not depend on the real AE process.
pub trait MemoryBackend {
    fn read(&self, address: u64, size: usize) -> Result<Vec<u8>>;
    fn region_at(&self, address: u64) -> Option<Region>;
    fn write(&self, address: u64, data: &[u8]) -> WriteAttempt;
}

impl MemoryBackend for Process {
    fn read(&self, address: u64, size: usize) -> Result<Vec<u8>> {
        Process::read(self, address, size).map_err(Error::Io)
    }

    fn region_at(&self, address: u64) -> Option<Region> {
        Process::region_at(self, address)
    }

    fn write(&self, address: u64, data: &[u8]) -> WriteAttempt {
        self.write_attempt(address, data)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
    pub action: &'static str,
    pub pid: u32,
    pub creation_time: u64,
    pub image: String,
    pub ae_version: String,
    pub flt_sha256: String,
    pub tdb_sha256: String,
    pub effect_match_name: String,
    pub match_name: String,
    pub address: u64,
    pub guid: String,
    pub parent: u64,
    pub pointer: u64,
    pub offset: u64,
    pub capacity: u64,
    pub original_raw: String,
    pub original_text: String,
    pub target_raw: String,
    pub target_text: String,
    pub target_fits: bool,
    pub current_raw: String,
    pub current_capacity_sha256: String,
    pub mapping_sha256: String,
    pub plan_sha256: Option<String>,
    pub plan_match: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnReport {
    pub action: &'static str,
    pub state: WriteState,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OffReport {
    pub action: &'static str,
    pub state: WriteState,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleReport {
    pub action: &'static str,
    pub cycles: u32,
    pub state: WriteState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationPlan {
    pub schema: String,
    pub acp: u32,
    pub mapping_sha256: String,
    pub scoped_sha256: Option<String>,
    pub effect_match_name: String,
    pub match_name: String,
    pub original: String,
    pub capacity: u64,
    pub parts: Vec<String>,
    pub target_text: String,
    pub target_hex: String,
}

pub struct Mapping {
    values: HashMap<String, String>,
    pub base_sha256: String,
    pub scoped_sha256: Option<String>,
    pub base_path: PathBuf,
    pub scoped_path: Option<PathBuf>,
}

impl Mapping {
    pub fn load(dict_dir: &Path) -> Result<Self> {
        let base_path = dict_dir.join("extra_overrides.json");
        let base_bytes = fs::read(&base_path)?;
        let base_sha256 = sha256_hex(&base_bytes);
        let root: serde_json::Value = serde_json::from_slice(&base_bytes)?;
        let object = root
            .as_object()
            .ok_or_else(|| Error::Message("extra_overrides.json 顶层不是对象".into()))?;
        let mut values = HashMap::new();
        for (key, value) in object {
            let Some(value) = value.as_str() else {
                continue;
            };
            if key.is_empty() || value.is_empty() {
                continue;
            }
            let parts: Vec<&str> = key.split('\x1f').collect();
            let scoped_key = parts.len() > 1
                && parts.iter().all(|part| !part.is_empty())
                && (parts.len() == 3 || (parts.len() == 4 && parts[0] == "param"));
            if parts.len() == 1 || (scoped_key && scoped_value_is_valid(value)) {
                values.insert(key.clone(), value.to_owned());
            }
        }

        let scoped_path = dict_dir.join("scoped_popup.json");
        let mut scoped_sha256 = None;
        if scoped_path.is_file()
            && object
                .get("\x1fscoped_popup_in_payload")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        {
            let bytes = fs::read(&scoped_path)?;
            scoped_sha256 = Some(sha256_hex(&bytes));
            let scoped: serde_json::Value = serde_json::from_slice(&bytes)?;
            if let Some(scoped) = scoped.as_object() {
                for (key, value) in scoped.iter().take(3000) {
                    let parts: Vec<&str> = key.split('\x1f').collect();
                    let Some(value) = value.as_str() else {
                        continue;
                    };
                    if parts.len() == 3
                        && parts.iter().all(|part| !part.is_empty())
                        && scoped_value_is_valid(value)
                    {
                        values.insert(key.clone(), value.to_owned());
                    }
                }
            }
        }

        Ok(Self {
            values,
            base_sha256,
            scoped_sha256,
            base_path,
            scoped_path: scoped_path.is_file().then_some(scoped_path),
        })
    }

    pub fn translate(&self, original: &[u8], effect: &str, parameter: &str) -> Result<Translation> {
        self.translate_with_encoding(original, effect, parameter, "mbcs")
    }

    pub fn translate_with_encoding(
        &self,
        original: &[u8],
        effect: &str,
        parameter: &str,
        encoding: &str,
    ) -> Result<Translation> {
        let utf8 = matches!(encoding, "utf8" | "utf-8");
        let decoded = if utf8 {
            std::str::from_utf8(original)
                .map_err(|_| Error::Message("原始 definition 不是有效 UTF-8".into()))?
                .into()
        } else {
            if !matches!(encoding, "mbcs" | "gbk") {
                return Err(Error::Message(format!("未核验下拉词典编码: {encoding}")));
            }
            if host::system_acp() != SUPPORTED_ACP {
                return Err(Error::Message(format!(
                    "系统 ACP 不是 936，无法复刻 Python mbcs: {}",
                    host::system_acp()
                )));
            }
            let (decoded, _, had_errors) = GBK.decode(original);
            if had_errors {
                return Err(Error::Message("原始 definition 不是有效 GBK/MBCS".into()));
            }
            decoded
        };
        let mut parts = Vec::new();
        for part in decoded.split('|') {
            parts.push(self.translate_part(part, effect, parameter));
        }
        let text = parts.join("|");
        let bytes = if utf8 {
            text.as_bytes().to_vec()
        } else {
            let (bytes, _, had_errors) = GBK.encode(&text);
            if had_errors {
                return Err(Error::Message("译文无法按 GBK/MBCS 编码".into()));
            }
            bytes.into_owned()
        };
        Ok(Translation { bytes, text, parts })
    }

    fn translate_part(&self, part: &str, effect: &str, parameter: &str) -> String {
        if part.is_empty() {
            return String::new();
        }
        let key = part.trim();
        if !effect.is_empty() && !parameter.is_empty() {
            let scoped_key = format!("{effect}\x1f{parameter}\x1f{key}");
            if let Some(value) = self.values.get(&scoped_key)
                && !value.is_empty()
            {
                return value.clone();
            }
        }
        if part
            .chars()
            .any(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch))
        {
            return part.to_owned();
        }
        self.values
            .get(key)
            .filter(|value| !value.is_empty())
            .cloned()
            .unwrap_or_else(|| part.to_owned())
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Translation {
    pub text: String,
    pub bytes: Vec<u8>,
    pub parts: Vec<String>,
}

fn scoped_value_is_valid(value: &str) -> bool {
    value.chars().count() <= 120
        && !value
            .chars()
            .any(|ch| matches!(ch, '|' | '\n' | '\r' | '\0' | '\x1f'))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordIdentity {
    pub effect_match_name: String,
    pub match_name: String,
    pub address: u64,
    pub guid: String,
    pub parent: u64,
    pub pointer: u64,
    pub offset: u64,
    pub capacity: u64,
    pub popup_vt: u64,
}

impl RecordIdentity {
    pub fn from_target(target: &SelectedTarget) -> Self {
        Self {
            effect_match_name: target.record.effect_match_name.clone(),
            match_name: target.record.match_name.clone(),
            address: target.record.address,
            guid: target.record.guid.clone(),
            parent: target.record.parent,
            pointer: target.record.pointer,
            offset: target.record.offset,
            capacity: target.record.capacity,
            popup_vt: target.popup_vt,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SelectedTarget {
    pub record: PopupRecord,
    pub popup_vt: u64,
    pub scan_pid: u32,
    pub scan_creation_time: u64,
    pub scan_image: String,
    pub ae_version: String,
    pub flt_sha256: String,
    pub tdb_sha256: String,
}

pub fn select_target(
    result: &ScanResult,
    address: u64,
    effect: &str,
    parameter: &str,
    expect_text: Option<&str>,
) -> Result<SelectedTarget> {
    let matching: Vec<&PopupRecord> = result
        .records
        .iter()
        .filter(|record| record.effect_match_name == effect && record.match_name == parameter)
        .collect();
    let record = matching
        .iter()
        .find(|record| record.address == address)
        .copied()
        .ok_or_else(|| {
            let addresses = matching
                .iter()
                .map(|record| format!("0x{:X}", record.address))
                .collect::<Vec<_>>()
                .join(", ");
            Error::Message(format!(
                "地址 0x{address:X} 不是 {effect}/{parameter} 的 popup 记录；候选: [{addresses}]"
            ))
        })?;
    if record.raw != record.original {
        return Err(Error::Message(format!(
            "记录当前内容不是原始英文: raw={} original={}",
            record.raw, record.original
        )));
    }
    if record.offset != POPUP_FIELD_OFFSET {
        return Err(Error::Message(format!(
            "记录字段偏移 {} 不是 {}",
            record.offset, POPUP_FIELD_OFFSET
        )));
    }
    if record.capacity == 0 || record.capacity > MAX_CAPACITY as u64 {
        return Err(Error::Message(format!(
            "记录 capacity 异常: {}",
            record.capacity
        )));
    }
    if let Some(expected) = expect_text
        && record.text != expected
    {
        return Err(Error::Message(format!(
            "记录原文 {:?} 不是预期 {:?}",
            record.text, expected
        )));
    }
    if !record.text.contains('|') {
        return Err(Error::Message("记录不是 | 分隔的 popup 定义".into()));
    }
    Ok(SelectedTarget {
        record: record.clone(),
        popup_vt: result.popup_vt,
        scan_pid: result.pid,
        scan_creation_time: result.creation_time,
        scan_image: result.image.clone(),
        ae_version: result.ae_version.clone(),
        flt_sha256: result.flt_sha256.clone(),
        tdb_sha256: result.tdb_sha256.clone(),
    })
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub raw: String,
    pub capacity: u64,
    pub capacity_bytes: String,
    pub capacity_sha256: String,
    pub region_base: u64,
    pub region_size: usize,
    pub region_protect: u32,
}

pub fn validate_live_identity<B: MemoryBackend>(
    backend: &B,
    identity: &RecordIdentity,
    require_raw: Option<&[u8]>,
) -> Result<Snapshot> {
    if identity.offset != POPUP_FIELD_OFFSET {
        return Err(Error::Message("记录偏移不是 +0x70".into()));
    }
    let head_len = (identity.offset as usize)
        .checked_add(8)
        .ok_or_else(|| Error::Message("字段偏移溢出".into()))?;
    let head = backend.read(identity.address, head_len.max(40))?;
    let vt = u64_at(&head, 0)?;
    if vt != identity.popup_vt {
        return Err(Error::Message(format!(
            "vtable 不匹配: 0x{vt:X} != 0x{:X}",
            identity.popup_vt
        )));
    }
    let guid = hex::encode(&head[8..24]);
    if !guid.eq_ignore_ascii_case(&identity.guid) {
        return Err(Error::Message(format!(
            "GUID 不匹配: {guid} != {}",
            identity.guid
        )));
    }
    if u64_at(&head, 32)? != identity.parent {
        return Err(Error::Message("parent 不匹配".into()));
    }
    if u64_at(&head, identity.offset as usize)? != identity.pointer {
        return Err(Error::Message("+0x70 pointer 不匹配".into()));
    }
    if identity.pointer == 0 || identity.capacity == 0 || identity.capacity > MAX_CAPACITY as u64 {
        return Err(Error::Message("pointer/capacity 异常".into()));
    }
    let capacity = identity.capacity as usize;
    let region = backend
        .region_at(identity.pointer)
        .ok_or_else(|| Error::Message("definition 指针未映射".into()))?;
    check_region(&region, identity.pointer, capacity)?;
    let capacity_bytes = backend.read(identity.pointer, capacity)?;
    if let Some(expected) = require_raw {
        if expected.len() + 1 > capacity {
            return Err(Error::Message("预期字符串加 NUL 超过 capacity".into()));
        }
        if capacity_bytes[..expected.len()] != *expected {
            return Err(Error::Message(format!(
                "当前 definition 不是预期字节: expected={} actual={}",
                hex::encode(expected),
                hex::encode(&capacity_bytes[..expected.len()])
            )));
        }
        if capacity_bytes[expected.len()] != 0 {
            return Err(Error::Message("definition 缺少结尾 NUL".into()));
        }
    }
    Ok(Snapshot {
        raw: require_raw.map(hex::encode).unwrap_or_default(),
        capacity: identity.capacity,
        capacity_bytes: hex::encode(&capacity_bytes),
        capacity_sha256: sha256_hex(&capacity_bytes),
        region_base: region.base,
        region_size: region.size,
        region_protect: region.protect,
    })
}

fn check_region(region: &Region, pointer: u64, capacity: usize) -> Result<()> {
    if region.state != MEM_COMMIT || region.kind != MEM_PRIVATE {
        return Err(Error::Message("definition 不在 committed 私有页".into()));
    }
    if region.protect != PAGE_READWRITE || region.protect & PAGE_GUARD != 0 {
        return Err(Error::Message(format!(
            "definition 页保护不是 PAGE_READWRITE: 0x{:X}",
            region.protect
        )));
    }
    if pointer
        .checked_add(capacity as u64)
        .is_none_or(|end| end > region.end())
    {
        return Err(Error::Message("definition 跨页；拒绝写入".into()));
    }
    Ok(())
}

pub fn load_plan(path: &Path) -> Result<TranslationPlan> {
    let bytes = fs::read(path)?;
    let plan: TranslationPlan = serde_json::from_slice(&bytes)?;
    if plan.schema != PLAN_SCHEMA {
        return Err(Error::Message(format!(
            "plan schema 不匹配: {}",
            plan.schema
        )));
    }
    Ok(plan)
}

pub fn verify_plan(
    plan: &TranslationPlan,
    mapping: &Mapping,
    record: &PopupRecord,
    translation: &Translation,
) -> Result<()> {
    if plan.acp != SUPPORTED_ACP || host::system_acp() != SUPPORTED_ACP {
        return Err(Error::Message(format!(
            "plan/system ACP 不匹配: plan={} system={}",
            plan.acp,
            host::system_acp()
        )));
    }
    if !plan
        .mapping_sha256
        .eq_ignore_ascii_case(&mapping.base_sha256)
    {
        return Err(Error::Message(
            "plan 的词典 SHA-256 与当前文件不匹配".into(),
        ));
    }
    if plan.scoped_sha256.as_deref() != mapping.scoped_sha256.as_deref() {
        return Err(Error::Message("plan 的 scoped 词典 SHA-256 不匹配".into()));
    }
    if plan.effect_match_name != record.effect_match_name || plan.match_name != record.match_name {
        return Err(Error::Message("plan 的 effect/parameter 不匹配".into()));
    }
    if !plan.original.eq_ignore_ascii_case(&record.original) {
        return Err(Error::Message("plan 的 original 不匹配".into()));
    }
    if plan.capacity != record.capacity {
        return Err(Error::Message("plan 的 capacity 不匹配".into()));
    }
    if plan.parts != translation.parts
        || plan.target_text != translation.text
        || !plan
            .target_hex
            .eq_ignore_ascii_case(&hex::encode(&translation.bytes))
    {
        return Err(Error::Message("plan 的译文与 Rust 词典结果不匹配".into()));
    }
    Ok(())
}

fn verify_plan_state(
    plan: &TranslationPlan,
    mapping: &Mapping,
    state: &WriteState,
    translation: &Translation,
) -> Result<()> {
    if plan.acp != SUPPORTED_ACP || host::system_acp() != SUPPORTED_ACP {
        return Err(Error::Message("plan/system ACP 不匹配".into()));
    }
    if !plan
        .mapping_sha256
        .eq_ignore_ascii_case(&mapping.base_sha256)
    {
        return Err(Error::Message(
            "plan 的词典 SHA-256 与当前文件不匹配".into(),
        ));
    }
    if plan.scoped_sha256.as_deref() != mapping.scoped_sha256.as_deref() {
        return Err(Error::Message("plan 的 scoped 词典 SHA-256 不匹配".into()));
    }
    if plan.effect_match_name != state.identity.effect_match_name
        || plan.match_name != state.identity.match_name
        || !plan.original.eq_ignore_ascii_case(&state.original_raw)
        || plan.capacity != state.identity.capacity
        || !plan.target_hex.eq_ignore_ascii_case(&state.target_raw)
        || plan.parts != translation.parts
        || plan.target_text != translation.text
    {
        return Err(Error::Message("plan 与 state 记录不一致".into()));
    }
    Ok(())
}

pub fn ensure_capacity(target: &[u8], capacity: u64) -> Result<()> {
    if target.is_empty() {
        return Err(Error::Message("译文为空".into()));
    }
    if target.len() + 1 > capacity as usize {
        return Err(Error::Message(format!(
            "译文 {} 字节 + NUL 超过 capacity {}；拒绝截断或扩容",
            target.len(),
            capacity
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub action: String,
    pub result: String,
    pub unix_ms: u64,
    pub detail: String,
    pub current_raw: String,
    pub capacity_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteState {
    pub schema: String,
    pub pid: u32,
    pub creation_time: u64,
    pub image: String,
    pub ae_version: String,
    pub flt_sha256: String,
    pub tdb_sha256: String,
    pub identity: RecordIdentity,
    pub original_raw: String,
    pub original_text: String,
    pub original_capacity: String,
    pub original_capacity_sha256: String,
    pub target_raw: String,
    pub target_text: String,
    pub target_sha256: String,
    pub mapping_sha256: String,
    pub scoped_sha256: Option<String>,
    pub plan_sha256: Option<String>,
    pub phase: String,
    pub cycles_completed: u32,
    pub last_capacity_sha256: String,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub history: Vec<HistoryEntry>,
}

impl WriteState {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)?;
        let state: Self = serde_json::from_slice(&bytes)?;
        if state.schema != STATE_SCHEMA {
            return Err(Error::Message(format!(
                "state schema 不匹配: {}",
                state.schema
            )));
        }
        Ok(state)
    }

    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_unix_ms = now_ms();
        let text = serde_json::to_vec_pretty(&self)?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&tmp, &text)?;
        if let Err(first) = fs::rename(&tmp, path) {
            if fs::remove_file(path).is_ok() {
                fs::rename(&tmp, path)?;
            } else {
                return Err(Error::Io(first));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CommonOptions {
    pub pid: u32,
    pub data_root: PathBuf,
    pub dict_dir: PathBuf,
    pub address: u64,
    pub effect: String,
    pub parameter: String,
    pub expect_text: Option<String>,
    pub plan: Option<PathBuf>,
    pub state_path: PathBuf,
    pub out: Option<PathBuf>,
}

pub fn run_check(options: &CommonOptions) -> Result<CheckReport> {
    let mapping = Mapping::load(&options.dict_dir)?;
    let plan = options.plan.as_deref().map(load_plan).transpose()?;
    let result = scan(options.pid, &options.data_root)?;
    let target = select_target(
        &result,
        options.address,
        &options.effect,
        &options.parameter,
        options.expect_text.as_deref(),
    )?;
    let original = hex::decode(&target.record.original)?;
    let translation = mapping.translate(
        &original,
        &target.record.effect_match_name,
        &target.record.match_name,
    )?;
    let plan_match = if let Some(plan) = &plan {
        verify_plan(plan, &mapping, &target.record, &translation)?;
        true
    } else {
        false
    };
    ensure_capacity(&translation.bytes, target.record.capacity)?;
    let process = Process::attach_ae_read(options.pid)?;
    check_process(&process, &target)?;
    let snapshot = validate_live_identity(
        &process,
        &RecordIdentity::from_target(&target),
        Some(&original),
    )?;
    Ok(CheckReport {
        action: "check",
        pid: target.scan_pid,
        creation_time: target.scan_creation_time,
        image: target.scan_image,
        ae_version: target.ae_version,
        flt_sha256: target.flt_sha256,
        tdb_sha256: target.tdb_sha256,
        effect_match_name: target.record.effect_match_name.clone(),
        match_name: target.record.match_name.clone(),
        address: target.record.address,
        guid: target.record.guid.clone(),
        parent: target.record.parent,
        pointer: target.record.pointer,
        offset: target.record.offset,
        capacity: target.record.capacity,
        original_raw: target.record.original.clone(),
        original_text: target.record.text.clone(),
        target_raw: hex::encode(&translation.bytes),
        target_text: translation.text.clone(),
        target_fits: true,
        current_raw: snapshot.raw,
        current_capacity_sha256: snapshot.capacity_sha256,
        mapping_sha256: mapping.base_sha256.clone(),
        plan_sha256: options
            .plan
            .as_ref()
            .map(|path| sha256_file(path))
            .transpose()?,
        plan_match,
    })
}

pub fn run_on(options: &CommonOptions) -> Result<OnReport> {
    let mapping = Mapping::load(&options.dict_dir)?;
    let plan = options.plan.as_deref().map(load_plan).transpose()?;
    let plan_sha256 = options
        .plan
        .as_ref()
        .map(|path| sha256_file(path))
        .transpose()?;

    if options.state_path.is_file() {
        let mut state = WriteState::load(&options.state_path)?;
        if state.phase == "on" {
            return Err(Error::Message(
                "state 已处于 on；必须先执行 off 恢复原文".into(),
            ));
        }
        if !matches!(state.phase.as_str(), "off" | "failed-restored") {
            return Err(Error::Message(format!(
                "state phase={} 不安全，拒绝再次写入",
                state.phase
            )));
        }
        if !state
            .mapping_sha256
            .eq_ignore_ascii_case(&mapping.base_sha256)
        {
            return Err(Error::Message("词典已变化；拒绝沿用旧 state 写入".into()));
        }
        if state.scoped_sha256.as_deref() != mapping.scoped_sha256.as_deref() {
            return Err(Error::Message("scoped 词典已变化；拒绝写入".into()));
        }
        let original = hex::decode(&state.original_raw)?;
        let target = hex::decode(&state.target_raw)?;
        let translation = mapping.translate(
            &original,
            &state.identity.effect_match_name,
            &state.identity.match_name,
        )?;
        if translation.bytes != target {
            return Err(Error::Message("按当前词典重算的译文与 state 不一致".into()));
        }
        if let Some(plan) = &plan {
            verify_plan_state(plan, &mapping, &state, &translation)?;
        }
        if let Some(expected) = &state.plan_sha256
            && plan_sha256.as_deref() != Some(expected.as_str())
        {
            return Err(Error::Message(
                "plan 文件已变化；拒绝沿用旧 state 写入".into(),
            ));
        }
        ensure_capacity(&target, state.identity.capacity)?;
        let process = Process::attach_ae_write(options.pid)?;
        check_state_process(&process, &state)?;
        let snapshot = validate_live_identity(&process, &state.identity, Some(&original))?;
        if snapshot.capacity_bytes != state.original_capacity {
            return Err(Error::Message(
                "当前完整缓冲区与 state 原始快照不一致；拒绝覆盖".into(),
            ));
        }
        push_history(
            &mut state,
            "on",
            "armed",
            "复用已验证 state",
            &snapshot.raw,
            &snapshot.capacity_sha256,
        );
        state.phase = "armed".into();
        state.save(&options.state_path)?;
        apply_target_with_backend(&process, &options.state_path, &mut state, &target)?;
        return Ok(OnReport {
            action: "on",
            state,
        });
    }
    let result = scan(options.pid, &options.data_root)?;
    let target = select_target(
        &result,
        options.address,
        &options.effect,
        &options.parameter,
        options.expect_text.as_deref(),
    )?;
    let original = hex::decode(&target.record.original)?;
    let translation = mapping.translate(
        &original,
        &target.record.effect_match_name,
        &target.record.match_name,
    )?;
    if let Some(plan) = &plan {
        verify_plan(plan, &mapping, &target.record, &translation)?;
    }
    ensure_capacity(&translation.bytes, target.record.capacity)?;
    let process = Process::attach_ae_write(options.pid)?;
    check_process(&process, &target)?;
    let identity = RecordIdentity::from_target(&target);
    let snapshot = validate_live_identity(&process, &identity, Some(&original))?;
    let now = now_ms();
    let mut state = WriteState {
        schema: STATE_SCHEMA.into(),
        pid: target.scan_pid,
        creation_time: target.scan_creation_time,
        image: target.scan_image.clone(),
        ae_version: target.ae_version.clone(),
        flt_sha256: target.flt_sha256.clone(),
        tdb_sha256: target.tdb_sha256.clone(),
        identity,
        original_raw: target.record.original.clone(),
        original_text: target.record.text.clone(),
        original_capacity: snapshot.capacity_bytes.clone(),
        original_capacity_sha256: snapshot.capacity_sha256.clone(),
        target_raw: hex::encode(&translation.bytes),
        target_text: translation.text.clone(),
        target_sha256: sha256_hex(&translation.bytes),
        mapping_sha256: mapping.base_sha256.clone(),
        scoped_sha256: mapping.scoped_sha256.clone(),
        plan_sha256,
        phase: "armed".into(),
        cycles_completed: 0,
        last_capacity_sha256: snapshot.capacity_sha256.clone(),
        created_unix_ms: now,
        updated_unix_ms: now,
        history: Vec::new(),
    };
    push_history(
        &mut state,
        "on",
        "armed",
        "首次保存完整原始缓冲区",
        &snapshot.raw,
        &snapshot.capacity_sha256,
    );
    state.save(&options.state_path)?;
    apply_target_with_backend(
        &process,
        &options.state_path,
        &mut state,
        &translation.bytes,
    )?;
    Ok(OnReport {
        action: "on",
        state,
    })
}

pub fn run_off(options: &CommonOptions) -> Result<OffReport> {
    let mut state = WriteState::load(&options.state_path)?;
    let process = Process::attach_ae_write(options.pid)?;
    check_state_process(&process, &state)?;
    restore_with_backend(&process, &options.state_path, &mut state)?;
    Ok(OffReport {
        action: "off",
        state,
    })
}

pub fn run_cycles(options: &CommonOptions, cycles: u32) -> Result<CycleReport> {
    if cycles == 0 || cycles > 10 {
        return Err(Error::Message("cycles 必须在 1..=10".into()));
    }
    for _ in 0..cycles {
        run_on(options)?;
        run_off(options)?;
    }
    let state = WriteState::load(&options.state_path)?;
    Ok(CycleReport {
        action: "cycle",
        cycles,
        state,
    })
}

/// Apply one target write without scanning or opening AE.
///
/// The caller is responsible for process identity and state ownership checks.
/// This is public so the E3.7b-F harness can exercise the real state machine
/// against an isolated buffer.
pub fn apply_target_with_backend<B: MemoryBackend>(
    backend: &B,
    state_path: &Path,
    state: &mut WriteState,
    target: &[u8],
) -> Result<()> {
    if state.phase == "on" {
        return Err(Error::Message("state 已处于 on；拒绝重复写入".into()));
    }
    if !matches!(state.phase.as_str(), "armed" | "off" | "failed-restored") {
        return Err(Error::Message(format!(
            "state phase={} 不安全，拒绝写入",
            state.phase
        )));
    }
    ensure_capacity(target, state.identity.capacity)?;
    let mut payload = target.to_vec();
    payload.push(0);
    let attempt = backend.write(state.identity.pointer, &payload);
    let verification = if attempt.result == WriteResult::Complete {
        validate_live_identity(backend, &state.identity, Some(target))
            .map_err(|error| format!("目标写入结果 complete 但校验失败: {error}"))
    } else {
        Err(format!(
            "目标写入失败({}): {}",
            attempt.result.label(),
            attempt.detail
        ))
    };
    match verification {
        Ok(snapshot) => {
            state.phase = "on".into();
            state.last_capacity_sha256 = snapshot.capacity_sha256.clone();
            push_history(
                state,
                "on",
                "written",
                "单记录写入并回读成功",
                &snapshot.raw,
                &snapshot.capacity_sha256,
            );
            state.save(state_path)?;
            Ok(())
        }
        Err(detail) => {
            push_history(state, "on", "write-error", &detail, "", "");
            let _ = state.save(state_path);
            match recover_original(backend, state_path, state) {
                Ok(()) => Err(Error::Message(format!("{detail}；已安全恢复原文"))),
                Err(restore_error) => Err(Error::Message(format!(
                    "{detail}；安全恢复失败: {restore_error}"
                ))),
            }
        }
    }
}

fn recover_original<B: MemoryBackend>(
    backend: &B,
    state_path: &Path,
    state: &mut WriteState,
) -> Result<()> {
    let original = hex::decode(&state.original_raw)?;
    if let Err(error) = validate_live_identity_any(backend, &state.identity) {
        push_history(state, "auto-restore", "blocked", &error.to_string(), "", "");
        state.phase = "failed-restore-required".into();
        state.save(state_path)?;
        return Err(error);
    }
    match restore_original(backend, state, &original) {
        Ok(snapshot) => {
            let capacity_matches = snapshot.capacity_bytes == state.original_capacity;
            state.last_capacity_sha256 = snapshot.capacity_sha256.clone();
            push_history(
                state,
                "auto-restore",
                if capacity_matches {
                    "restored"
                } else {
                    "restored-capacity-mismatch"
                },
                "写入失败后的安全恢复",
                &snapshot.raw,
                &snapshot.capacity_sha256,
            );
            if capacity_matches {
                state.phase = "failed-restored".into();
                state.save(state_path)?;
                Ok(())
            } else {
                state.phase = "restored-capacity-mismatch".into();
                state.save(state_path)?;
                Err(Error::Message(
                    "安全恢复后完整 capacity 缓冲区与原始快照不一致".into(),
                ))
            }
        }
        Err(error) => {
            push_history(
                state,
                "auto-restore",
                "restore-failed",
                &error.to_string(),
                "",
                "",
            );
            state.phase = "failed-restore-required".into();
            state.save(state_path)?;
            Err(error)
        }
    }
}

fn restore_original<B: MemoryBackend>(
    backend: &B,
    state: &WriteState,
    original: &[u8],
) -> Result<Snapshot> {
    let mut payload = original.to_vec();
    payload.push(0);
    let attempt = backend.write(state.identity.pointer, &payload);
    if attempt.result != WriteResult::Complete {
        return Err(Error::Message(format!(
            "恢复写入失败({}): {}",
            attempt.result.label(),
            attempt.detail
        )));
    }
    validate_live_identity(backend, &state.identity, Some(original))
}

fn validate_live_identity_any<B: MemoryBackend>(
    backend: &B,
    identity: &RecordIdentity,
) -> Result<Snapshot> {
    validate_live_identity(backend, identity, None)
}

/// Restore the saved original bytes without opening AE.
///
/// The caller must first verify the process/state identity. The function still
/// enforces the phase gate and byte-level target/restore checks.
pub fn restore_with_backend<B: MemoryBackend>(
    backend: &B,
    state_path: &Path,
    state: &mut WriteState,
) -> Result<()> {
    let original = hex::decode(&state.original_raw)?;
    let target = hex::decode(&state.target_raw)?;

    if state.phase == "off" {
        let snapshot = validate_live_identity(backend, &state.identity, Some(&original))?;
        if snapshot.capacity_bytes != state.original_capacity {
            return Err(Error::Message(
                "state=off 但完整缓冲区与原始快照不一致".into(),
            ));
        }
        return Ok(());
    }
    if !matches!(
        state.phase.as_str(),
        "on" | "restore-failed" | "restored-capacity-mismatch" | "failed-restore-required"
    ) {
        return Err(Error::Message(format!(
            "state phase={} 不允许 off",
            state.phase
        )));
    }

    let strict_target = state.phase == "on";
    let snapshot = match validate_live_identity(
        backend,
        &state.identity,
        strict_target.then_some(target.as_slice()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            if strict_target {
                push_history(state, "off", "fail-closed", &error.to_string(), "", "");
                let _ = state.save(state_path);
            }
            return Err(error);
        }
    };
    push_history(
        state,
        "off",
        "restoring",
        if strict_target {
            "确认当前为目标译文后恢复"
        } else {
            "重试恢复上次未完成的 off"
        },
        &snapshot.raw,
        &snapshot.capacity_sha256,
    );
    state.phase = "restoring".into();
    state.save(state_path)?;

    match restore_original(backend, state, &original) {
        Ok(snapshot) => {
            let capacity_matches = snapshot.capacity_bytes == state.original_capacity;
            state.last_capacity_sha256 = snapshot.capacity_sha256.clone();
            state.cycles_completed = state.cycles_completed.saturating_add(1);
            push_history(
                state,
                "off",
                if capacity_matches {
                    "restored"
                } else {
                    "restored-capacity-mismatch"
                },
                "写回原始英文并逐字节核对",
                &snapshot.raw,
                &snapshot.capacity_sha256,
            );
            if capacity_matches {
                state.phase = "off".into();
                state.save(state_path)?;
                Ok(())
            } else {
                state.phase = "restored-capacity-mismatch".into();
                state.save(state_path)?;
                Err(Error::Message(
                    "英文字符串已恢复，但完整 capacity 缓冲区与原始快照不一致".into(),
                ))
            }
        }
        Err(error) => {
            push_history(state, "off", "restore-failed", &error.to_string(), "", "");
            state.phase = "restore-failed".into();
            state.save(state_path)?;
            Err(error)
        }
    }
}

fn check_process(process: &Process, target: &SelectedTarget) -> Result<()> {
    if process.pid() != target.scan_pid
        || process.creation_time() != target.scan_creation_time
        || !process
            .image()
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.scan_image)
    {
        return Err(Error::Message(
            "AE 进程身份与扫描时不一致（可能已重启）；拒绝写入".into(),
        ));
    }
    Ok(())
}

fn check_state_process(process: &Process, state: &WriteState) -> Result<()> {
    if process.pid() != state.pid
        || process.creation_time() != state.creation_time
        || !process
            .image()
            .to_string_lossy()
            .eq_ignore_ascii_case(&state.image)
    {
        return Err(Error::Message(
            "AE 进程身份与 state 不一致（可能已重启）；拒绝写入".into(),
        ));
    }
    Ok(())
}

fn push_history(
    state: &mut WriteState,
    action: &str,
    result: &str,
    detail: &str,
    current_raw: &str,
    capacity_sha256: &str,
) {
    state.history.push(HistoryEntry {
        action: action.into(),
        result: result.into(),
        unix_ms: now_ms(),
        detail: truncate(detail, 500),
        current_raw: current_raw.into(),
        capacity_sha256: capacity_sha256.into(),
    });
    if state.history.len() > 200 {
        let drop = state.history.len() - 200;
        state.history.drain(0..drop);
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.into();
    }
    value.chars().take(limit).collect()
}

fn u64_at(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| Error::Message("读取结构字段越界".into()))?;
    let mut array = [0u8; 8];
    array.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(array))
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn sha256_file(path: &Path) -> Result<String> {
    Ok(sha256_hex(&fs::read(path)?))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

pub fn write_report(path: &Path, value: &impl Serialize) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}
