//! Memory and scan boundary for the popup session.
//!
//! Production uses `NativeBackend`; lifecycle tests use a scripted backend
//! with the same identity/byte checks. No test path opens After Effects.

use std::{collections::HashSet, io, path::PathBuf};

use aelocalizer_popup_scan::{DiscoveryState, ScanError, scan};
use aelocalizer_popup_write::{
    Error as WriteError, RecordIdentity, host::Process, host::WriteResult, validate_live_identity,
};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub pid: u32,
    pub creation_time: u64,
    pub image: String,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Write(#[from] WriteError),
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Hex(#[from] hex::FromHexError),
}

pub type Result<T> = std::result::Result<T, SessionError>;

#[derive(Clone, Debug)]
pub struct BackendRecord {
    pub identity: RecordIdentity,
    pub original: Vec<u8>,
    pub original_capacity: Vec<u8>,
}

/// A fresh snapshot of the rows reachable from validated, previously seen parades.
pub struct KnownScan {
    pub records: Vec<BackendRecord>,
    pub conflicting_pointers: HashSet<u64>,
}

/// Read-only scan provenance used by baseline keys and diagnostics.
#[derive(Clone, Debug, Default)]
pub struct ScanMeta {
    pub identity: String,
    pub diagnostics: serde_json::Value,
}

/// Byte-level operations used by `PopupSession`.
///
/// `expected` is the exact string currently believed to be in memory. The
/// backend validates it immediately before writing so a stale scan cannot
/// overwrite an unrelated definition.
pub trait PopupBackend: Send {
    fn prepare_scan(&mut self) {}

    fn prepare_known_scan(&mut self, _discovery: &DiscoveryState, _visible_streams: &[u64]) {}

    fn cancel_prepared_known_scan(&mut self) {}

    fn invalidate_scan_cache(&mut self) {}

    fn scan_known(
        &mut self,
        _target: &Target,
        _discovery: &DiscoveryState,
        _visible_streams: &[u64],
    ) -> Result<Option<KnownScan>> {
        Ok(None)
    }

    fn scan(&mut self, target: &Target) -> Result<Vec<BackendRecord>>;
    fn read(&mut self, identity: &RecordIdentity) -> Result<Vec<u8>>;

    /// Read several capacity snapshots in one backend round trip. The default
    /// preserves per-record semantics; the Frida agent batches a single RPC.
    fn read_many(&mut self, identities: &[RecordIdentity]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(identities.len());
        for identity in identities {
            out.push(self.read(identity)?);
        }
        Ok(out)
    }

    fn write(&mut self, identity: &RecordIdentity, expected: &[u8], target: &[u8]) -> Result<()>;
    fn restore(
        &mut self,
        identity: &RecordIdentity,
        expected: Option<&[u8]>,
        original: &[u8],
        original_capacity: &[u8],
    ) -> Result<()>;

    /// Provenance of the last scan. Defaults to unknown for scripted backends.
    fn scan_meta(&self) -> ScanMeta {
        ScanMeta::default()
    }

    fn kind(&self) -> &'static str {
        "rust-native"
    }
}

pub struct NativeBackend {
    target: Target,
    data_root: PathBuf,
    meta: ScanMeta,
}

impl NativeBackend {
    pub fn new(target: Target, data_root: impl Into<PathBuf>) -> Self {
        Self {
            target,
            data_root: data_root.into(),
            meta: ScanMeta::default(),
        }
    }

    fn process(&self) -> Result<Process> {
        let process = Process::attach_ae_write(self.target.pid)?;
        if process.pid() != self.target.pid
            || process.creation_time() != self.target.creation_time
            || !process
                .image()
                .to_string_lossy()
                .eq_ignore_ascii_case(&self.target.image)
        {
            return Err(SessionError::Message(
                "AE 进程身份与 popup session 不一致".into(),
            ));
        }
        Ok(process)
    }
}

impl PopupBackend for NativeBackend {
    fn scan(&mut self, target: &Target) -> Result<Vec<BackendRecord>> {
        if target != &self.target {
            return Err(SessionError::Message(
                "popup scan 目标与 native backend 不一致".into(),
            ));
        }
        let result = scan(self.target.pid, &self.data_root)?;
        if result.pid != self.target.pid
            || result.creation_time != self.target.creation_time
            || !result.image.eq_ignore_ascii_case(&self.target.image)
        {
            return Err(SessionError::Message(
                "popup scan 的 AE 身份与 session 不一致".into(),
            ));
        }
        self.meta = ScanMeta {
            identity: format!(
                "{}|{}|{}|{}",
                result.ae_version,
                result.flt_sha256,
                result.tdb_sha256,
                result.diagnostics.encoding
            ),
            diagnostics: serde_json::to_value(&result.diagnostics)
                .unwrap_or(serde_json::Value::Null),
        };
        let process = self.process()?;
        let mut records = Vec::with_capacity(result.records.len());
        for record in &result.records {
            let identity = RecordIdentity {
                effect_match_name: record.effect_match_name.clone(),
                match_name: record.match_name.clone(),
                address: record.address,
                guid: record.guid.clone(),
                parent: record.parent,
                pointer: record.pointer,
                offset: record.offset,
                capacity: record.capacity,
                popup_vt: result.popup_vt,
            };
            let original = hex::decode(&record.raw)?;
            let snapshot = validate_live_identity(&process, &identity, None)?;
            let capacity_bytes = hex::decode(&snapshot.capacity_bytes)?;
            if capacity_bytes.len() as u64 != identity.capacity
                || !capacity_bytes.starts_with(&original)
                || capacity_bytes.get(original.len()) != Some(&0)
            {
                return Err(SessionError::Message(format!(
                    "{}@0x{:X} 的 capacity 快照与扫描结果不一致",
                    record.match_name, record.address
                )));
            }
            records.push(BackendRecord {
                identity,
                original,
                original_capacity: capacity_bytes,
            });
        }
        Ok(records)
    }

    fn read(&mut self, identity: &RecordIdentity) -> Result<Vec<u8>> {
        let process = self.process()?;
        let snapshot = validate_live_identity(&process, identity, None)?;
        Ok(hex::decode(&snapshot.capacity_bytes)?)
    }

    fn write(&mut self, identity: &RecordIdentity, expected: &[u8], target: &[u8]) -> Result<()> {
        let process = self.process()?;
        validate_live_identity(&process, identity, Some(expected))?;
        let mut payload = target.to_vec();
        payload.push(0);
        let attempt = process.write_attempt(identity.pointer, &payload);
        if attempt.result != WriteResult::Complete {
            return Err(SessionError::Message(format!(
                "popup 写入失败({}): {}",
                attempt.result.label(),
                attempt.detail
            )));
        }
        validate_live_identity(&process, identity, Some(target))?;
        Ok(())
    }

    fn restore(
        &mut self,
        identity: &RecordIdentity,
        expected: Option<&[u8]>,
        original: &[u8],
        original_capacity: &[u8],
    ) -> Result<()> {
        let process = self.process()?;
        validate_live_identity(&process, identity, expected)?;
        let mut payload = original.to_vec();
        payload.push(0);
        let attempt = process.write_attempt(identity.pointer, &payload);
        if attempt.result != WriteResult::Complete {
            return Err(SessionError::Message(format!(
                "popup 恢复失败({}): {}",
                attempt.result.label(),
                attempt.detail
            )));
        }
        let snapshot = validate_live_identity(&process, identity, Some(original))?;
        if !snapshot
            .capacity_bytes
            .eq_ignore_ascii_case(&hex::encode(original_capacity))
        {
            return Err(SessionError::Message(
                "原始字符串已写回，但 capacity 缓冲区与基线不一致".into(),
            ));
        }
        Ok(())
    }

    fn scan_meta(&self) -> ScanMeta {
        self.meta.clone()
    }
}
