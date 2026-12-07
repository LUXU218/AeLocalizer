//! Frida-agent popup backend.
//!
//! Scanning stays in the proven read-only scanner. Every byte read used as a
//! write precondition, every real write and every restore goes through RPC on
//! the guard's single verified Frida session. The Rust side never opens a
//! writable process handle for popup definitions.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use aelocalizer_popup_scan::{
    DiscoveryIdentity, DiscoveryState, ParadeCache, ScanResult, scan, scan_builtin, scan_cached,
};
use aelocalizer_popup_write::RecordIdentity;
use serde_json::{Value, json};

use crate::backend::{
    BackendRecord, KnownScan, PopupBackend, Result, ScanMeta, SessionError, Target,
};

/// Extension appended to the production language agent. It installs no hooks
/// and is inert until the guard calls its RPCs.
pub const POPUP_AGENT_EXTENSION: &str = include_str!("popup_agent.js");
pub const POPUP_AGENT_PROTOCOL: u64 = 1;
pub const POPUP_FIELD_OFFSET: u64 = 0x70;

const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const BATCH_TIMEOUT: Duration = Duration::from_secs(120);

/// RPC channel to the guard's loaded production agent.
pub trait PopupRpc: Send + Sync {
    fn call(
        &self,
        method: &str,
        args: &[Value],
        timeout: Duration,
    ) -> std::result::Result<Value, String>;
}

pub type SharedPopupRpc = Arc<dyn PopupRpc>;
pub type PopupRpcSlot = Arc<Mutex<Option<SharedPopupRpc>>>;

pub fn rpc_slot() -> PopupRpcSlot {
    Arc::new(Mutex::new(None))
}

pub struct AgentPopupBackend {
    target: Target,
    data_root: PathBuf,
    rpc: PopupRpcSlot,
    identity: String,
    diagnostics: Value,
    batch_ms: AtomicU64,
    early_scan: Option<JoinHandle<Option<ScanResult>>>,
    early_known_scan: Option<PreparedKnownScan>,
    parade_cache: Option<ParadeCache>,
}

struct PreparedKnownScan {
    discovery_identity: Option<DiscoveryIdentity>,
    visible_streams: Vec<u64>,
    worker: JoinHandle<Option<ScanResult>>,
}

#[derive(Clone, Copy)]
enum ScanOverlap {
    None,
    Attach,
    Title,
}

impl AgentPopupBackend {
    pub fn new(target: Target, data_root: impl Into<PathBuf>, rpc: PopupRpcSlot) -> Self {
        Self {
            target,
            data_root: data_root.into(),
            rpc,
            identity: String::new(),
            diagnostics: Value::Null,
            batch_ms: AtomicU64::new(0),
            early_scan: None,
            early_known_scan: None,
            parade_cache: None,
        }
    }

    pub fn batch_ms(&self) -> u64 {
        self.batch_ms.load(Ordering::Relaxed)
    }

    fn channel(&self) -> Result<SharedPopupRpc> {
        self.rpc
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or_else(|| SessionError::Message("popup-agent-not-attached".into()))
    }

    fn ping(&self) -> Result<()> {
        let value = self.call("aelocPopupPing", &[])?;
        let object = value
            .as_object()
            .ok_or_else(|| SessionError::Message("popup-agent-ping-response".into()))?;
        if object.get("ok").and_then(Value::as_bool) != Some(true)
            || object.get("protocol").and_then(Value::as_u64) != Some(POPUP_AGENT_PROTOCOL)
            || object.get("fieldOffset").and_then(Value::as_u64) != Some(POPUP_FIELD_OFFSET)
        {
            return Err(SessionError::Message(
                "popup-agent-protocol-mismatch".into(),
            ));
        }
        Ok(())
    }

    fn call(&self, method: &str, args: &[Value]) -> Result<Value> {
        self.call_with(method, args, RPC_TIMEOUT)
    }

    fn call_with(&self, method: &str, args: &[Value], timeout: Duration) -> Result<Value> {
        let channel = self.channel()?;
        channel
            .call(method, args, timeout)
            .map_err(SessionError::Message)
    }

    fn object(&self, method: &str, value: Value) -> Result<serde_json::Map<String, Value>> {
        let object = value
            .as_object()
            .cloned()
            .ok_or_else(|| SessionError::Message(format!("{method}:response")))?;
        if object.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = object
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(SessionError::Message(format!("{method}:{error}")));
        }
        Ok(object)
    }

    fn args(identity: &RecordIdentity) -> Vec<Value> {
        vec![
            json!(format!("0x{:X}", identity.address)),
            json!(identity.guid),
            json!(format!("0x{:X}", identity.parent)),
            json!(format!("0x{:X}", identity.pointer)),
            json!(format!("0x{:X}", identity.offset)),
            json!(format!("0x{:X}", identity.popup_vt)),
            json!(identity.capacity),
        ]
    }

    fn read_capacity(&self, identity: &RecordIdentity) -> Result<Vec<u8>> {
        let value = self.call("aelocPopupRead", &Self::args(identity))?;
        let object = self.object("aelocPopupRead", value)?;
        let bytes = object
            .get("bytes")
            .and_then(Value::as_str)
            .ok_or_else(|| SessionError::Message("popup-agent-read:bytes".into()))?;
        let bytes = hex::decode(bytes)?;
        if bytes.len() as u64 != identity.capacity {
            return Err(SessionError::Message(format!(
                "{}@0x{:X} agent 读取长度与 capacity 不一致",
                identity.match_name, identity.address
            )));
        }
        Ok(bytes)
    }

    fn read_capacity_many(&self, identities: &[RecordIdentity]) -> Result<Vec<Vec<u8>>> {
        let items: Vec<Value> = identities
            .iter()
            .map(|identity| {
                json!([
                    format!("0x{:X}", identity.address),
                    identity.guid,
                    format!("0x{:X}", identity.parent),
                    format!("0x{:X}", identity.pointer),
                    format!("0x{:X}", identity.offset),
                    format!("0x{:X}", identity.popup_vt),
                    identity.capacity,
                ])
            })
            .collect();
        let value = self.call_with("aelocPopupReadMany", &[json!(items)], BATCH_TIMEOUT)?;
        let object = self.object("aelocPopupReadMany", value)?;
        if let Some(ms) = object.get("ms").and_then(Value::as_u64) {
            self.batch_ms.store(ms, Ordering::Relaxed);
        }
        let results = object
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| SessionError::Message("popup-agent-read-many:results".into()))?;
        if results.len() != identities.len() {
            return Err(SessionError::Message("popup-agent-read-many:length".into()));
        }
        let mut out = Vec::with_capacity(identities.len());
        for (identity, result) in identities.iter().zip(results) {
            let object = result
                .as_object()
                .ok_or_else(|| SessionError::Message("popup-agent-read-many:item".into()))?;
            if object.get("ok").and_then(Value::as_bool) != Some(true) {
                let error = object
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Err(SessionError::Message(format!(
                    "{}@0x{:X}:{error}",
                    identity.match_name, identity.address
                )));
            }
            let bytes = object
                .get("bytes")
                .and_then(Value::as_str)
                .ok_or_else(|| SessionError::Message("popup-agent-read-many:bytes".into()))?;
            let bytes = hex::decode(bytes)?;
            if bytes.len() as u64 != identity.capacity {
                return Err(SessionError::Message(format!(
                    "{}@0x{:X} agent 读取长度与 capacity 不一致",
                    identity.match_name, identity.address
                )));
            }
            out.push(bytes);
        }
        Ok(out)
    }

    fn write_bytes(
        &self,
        identity: &RecordIdentity,
        expected: Option<&[u8]>,
        target: &[u8],
    ) -> Result<()> {
        let args = vec![
            json!(format!("0x{:X}", identity.address)),
            json!(identity.guid),
            json!(format!("0x{:X}", identity.parent)),
            json!(format!("0x{:X}", identity.pointer)),
            json!(format!("0x{:X}", identity.offset)),
            json!(format!("0x{:X}", identity.popup_vt)),
            json!(identity.capacity),
            json!(expected.map(hex::encode)),
            json!(hex::encode(target)),
        ];
        let value = self.call("aelocPopupWrite", &args)?;
        self.object("aelocPopupWrite", value).map(|_| ())
    }
    fn verify_scan(&mut self, result: ScanResult, overlap: ScanOverlap) -> Result<KnownScan> {
        if result.pid != self.target.pid
            || result.creation_time != self.target.creation_time
            || !result.image.eq_ignore_ascii_case(&self.target.image)
        {
            return Err(SessionError::Message(
                "popup scan 的 AE 身份与 session 不一致".into(),
            ));
        }
        let identity = format!(
            "{}|{}|{}|{}",
            result.ae_version, result.flt_sha256, result.tdb_sha256, result.diagnostics.encoding
        );
        let mut diagnostics = json!({
            "backend": "rust-frida-agent",
            "source": "read-only-scan/agent-verified",
            "identity": identity,
            "encoding": result.diagnostics.encoding,
            "rows": result.diagnostics.rows,
            "records": result.diagnostics.records,
            "vt_mismatch": result.diagnostics.vt_mismatch,
            "ptr_invalid": result.diagnostics.ptr_invalid,
            "alias_conflicts": result.diagnostics.alias_conflicts,
            "scan_millis": result.diagnostics.scan_millis,
            "scan_overlapped_attach": matches!(overlap, ScanOverlap::Attach),
            "scan_overlapped_title": matches!(overlap, ScanOverlap::Title),
            "scope": if result.reused_parades { "known-parades" } else { "full" },
            "visible_roots": result.visible_roots,
            "timings": result.diagnostics.timings,
            "popup_vt": format!("0x{:X}", result.popup_vt),
            "field_offset": POPUP_FIELD_OFFSET,
        });
        let identities: Vec<RecordIdentity> = result
            .records
            .iter()
            .map(|record| RecordIdentity {
                effect_match_name: record.effect_match_name.clone(),
                match_name: record.match_name.clone(),
                address: record.address,
                guid: record.guid.clone(),
                parent: record.parent,
                pointer: record.pointer,
                offset: record.offset,
                capacity: record.capacity,
                popup_vt: result.popup_vt,
            })
            .collect();
        let snapshots = self.read_capacity_many(&identities)?;
        let mut records = Vec::with_capacity(result.records.len());
        for ((record, identity), capacity_bytes) in
            result.records.iter().zip(identities).zip(snapshots)
        {
            let original = hex::decode(&record.raw)?;
            if !capacity_bytes.starts_with(&original)
                || capacity_bytes.get(original.len()) != Some(&0)
            {
                return Err(SessionError::Message(format!(
                    "{}@0x{:X} 的 agent capacity 快照与扫描结果不一致",
                    record.match_name, record.address
                )));
            }
            records.push(BackendRecord {
                identity,
                original,
                original_capacity: capacity_bytes,
            });
        }
        let batch_ms = self.batch_ms();
        if let Some(object) = diagnostics.as_object_mut() {
            object.insert("batch_ms".to_owned(), json!(batch_ms));
        }
        self.identity = identity;
        self.diagnostics = diagnostics;
        self.parade_cache = Some(result.parade_cache);
        Ok(KnownScan {
            records,
            conflicting_pointers: result.conflicting_pointers,
        })
    }

    fn check_target(&self, target: &Target) -> Result<()> {
        if target == &self.target {
            Ok(())
        } else {
            Err(SessionError::Message(
                "popup scan 目标与 agent backend 不一致".into(),
            ))
        }
    }
}

impl PopupBackend for AgentPopupBackend {
    fn prepare_scan(&mut self) {
        if self.early_scan.is_some() || !self.identity.is_empty() {
            return;
        }
        let pid = self.target.pid;
        let root = self.data_root.clone();
        self.early_scan = thread::Builder::new()
            .name("popup-read-only-scan".into())
            .spawn(move || scan_builtin(pid, &root).ok())
            .ok();
    }

    fn scan(&mut self, target: &Target) -> Result<Vec<BackendRecord>> {
        self.check_target(target)?;
        self.ping()?;
        if let Some(early) = self.early_scan.take()
            && let Ok(Some(result)) = early.join()
            && let Ok(records) = self.verify_scan(result, ScanOverlap::Attach)
        {
            return Ok(records.records);
        }
        let result = scan(self.target.pid, &self.data_root)?;
        Ok(self.verify_scan(result, ScanOverlap::None)?.records)
    }

    fn prepare_known_scan(&mut self, discovery: &DiscoveryState, visible_streams: &[u64]) {
        let Some(cache) = self.parade_cache.clone() else {
            return;
        };
        let pid = self.target.pid;
        let data_root = self.data_root.clone();
        let discovery = discovery.clone();
        let discovery_identity = discovery.identity().cloned();
        let streams = visible_streams.to_vec();
        let worker = thread::Builder::new()
            .name("popup-known-scan".into())
            .spawn(move || {
                scan_cached(pid, &data_root, &cache, &discovery, &streams)
                    .ok()
                    .flatten()
            });
        if let Ok(worker) = worker {
            self.early_known_scan = Some(PreparedKnownScan {
                discovery_identity,
                visible_streams: visible_streams.to_vec(),
                worker,
            });
        }
    }

    fn cancel_prepared_known_scan(&mut self) {
        self.early_known_scan = None;
    }

    fn invalidate_scan_cache(&mut self) {
        self.early_scan = None;
        self.cancel_prepared_known_scan();
        self.parade_cache = None;
    }

    fn scan_known(
        &mut self,
        target: &Target,
        discovery: &DiscoveryState,
        visible_streams: &[u64],
    ) -> Result<Option<KnownScan>> {
        self.check_target(target)?;
        let prepared = self.early_known_scan.take();
        if self.parade_cache.is_none() {
            return Ok(None);
        }
        self.ping()?;
        if let Some(prepared) = prepared
            && prepared.discovery_identity.as_ref() == discovery.identity()
            && prepared.visible_streams == visible_streams
            && let Ok(Some(result)) = prepared.worker.join()
            && let Ok(records) = self.verify_scan(result, ScanOverlap::Title)
        {
            return Ok(Some(records));
        }
        let Some(cache) = &self.parade_cache else {
            return Ok(None);
        };
        let result = scan_cached(
            self.target.pid,
            &self.data_root,
            cache,
            discovery,
            visible_streams,
        )?;
        result
            .map(|result| self.verify_scan(result, ScanOverlap::None))
            .transpose()
    }

    fn read(&mut self, identity: &RecordIdentity) -> Result<Vec<u8>> {
        self.read_capacity(identity)
    }

    fn read_many(&mut self, identities: &[RecordIdentity]) -> Result<Vec<Vec<u8>>> {
        self.read_capacity_many(identities)
    }

    fn write(&mut self, identity: &RecordIdentity, expected: &[u8], target: &[u8]) -> Result<()> {
        self.write_bytes(identity, Some(expected), target)
    }

    fn restore(
        &mut self,
        identity: &RecordIdentity,
        expected: Option<&[u8]>,
        original: &[u8],
        _original_capacity: &[u8],
    ) -> Result<()> {
        self.write_bytes(identity, expected, original)?;
        let snapshot = self.read_capacity(identity)?;
        if snapshot.len() < original.len() + 1
            || !snapshot.starts_with(original)
            || snapshot.get(original.len()) != Some(&0)
        {
            return Err(SessionError::Message("agent 已写回原文但回读不一致".into()));
        }
        Ok(())
    }

    fn scan_meta(&self) -> ScanMeta {
        ScanMeta {
            identity: self.identity.clone(),
            diagnostics: self.diagnostics.clone(),
        }
    }

    fn kind(&self) -> &'static str {
        "rust-frida-agent"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct FakeRpc {
        calls: Mutex<Vec<(String, Vec<Value>)>>,
        read_bytes: Vec<u8>,
        protocol: u64,
    }

    impl PopupRpc for FakeRpc {
        fn call(
            &self,
            method: &str,
            args: &[Value],
            _timeout: Duration,
        ) -> std::result::Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), args.to_vec()));
            Ok(match method {
                "aelocPopupPing" => json!({
                    "ok": true,
                    "protocol": self.protocol,
                    "fieldOffset": POPUP_FIELD_OFFSET,
                }),
                "aelocPopupRead" => json!({"ok": true, "bytes": hex::encode(&self.read_bytes)}),
                "aelocPopupReadMany" => {
                    let count = args.first().and_then(Value::as_array).map_or(0, Vec::len);
                    json!({
                        "ok": true,
                        "results": (0..count)
                            .map(|_| json!({"ok": true, "bytes": hex::encode(&self.read_bytes)}))
                            .collect::<Vec<_>>(),
                    })
                }
                "aelocPopupWrite" => json!({"ok": true, "bytes": ""}),
                _ => json!({"ok": false, "error": "unknown"}),
            })
        }
    }

    fn identity(capacity: u64) -> RecordIdentity {
        RecordIdentity {
            effect_match_name: "Effect".into(),
            match_name: "Effect/Popup".into(),
            address: 0x2000,
            guid: "00112233445566778899aabbccddeeff".into(),
            parent: 0x100,
            pointer: 0x3000,
            offset: POPUP_FIELD_OFFSET,
            capacity,
            popup_vt: 0x9000,
        }
    }

    fn backend(rpc: Arc<FakeRpc>) -> AgentPopupBackend {
        let slot = rpc_slot();
        *slot.lock().unwrap() = Some(rpc);
        AgentPopupBackend::new(
            Target {
                pid: 4,
                creation_time: 5,
                image: "AfterFX.exe".into(),
            },
            ".",
            slot,
        )
    }

    #[test]
    fn write_uses_hex_arguments_and_requires_agent_ack() {
        let rpc = Arc::new(FakeRpc {
            calls: Mutex::new(Vec::new()),
            read_bytes: b"Red|Green\0".to_vec(),
            protocol: POPUP_AGENT_PROTOCOL,
        });
        let mut backend = backend(Arc::clone(&rpc));
        let id = identity(10);
        backend.write(&id, b"Red|Green", b"Red|Blu").unwrap();
        let calls = rpc.calls.lock().unwrap();
        let (method, args) = calls.last().unwrap();
        assert_eq!(method, "aelocPopupWrite");
        assert_eq!(args[0], json!("0x2000"));
        assert_eq!(args[3], json!("0x3000"));
        assert_eq!(args[7], json!(hex::encode(b"Red|Green")));
        assert_eq!(args[8], json!(hex::encode(b"Red|Blu")));
    }

    #[test]
    fn read_rejects_a_capacity_mismatch() {
        let rpc = Arc::new(FakeRpc {
            calls: Mutex::new(Vec::new()),
            read_bytes: b"short".to_vec(),
            protocol: POPUP_AGENT_PROTOCOL,
        });
        let mut backend = backend(rpc);
        let error = backend.read(&identity(10)).unwrap_err();
        assert!(error.to_string().contains("长度"));
    }

    #[test]
    fn missing_or_incompatible_extension_fails_closed() {
        let rpc = Arc::new(FakeRpc {
            calls: Mutex::new(Vec::new()),
            read_bytes: Vec::new(),
            protocol: POPUP_AGENT_PROTOCOL + 1,
        });
        let backend = backend(rpc);
        assert!(backend.ping().is_err());

        let empty = rpc_slot();
        let backend = AgentPopupBackend::new(
            Target {
                pid: 4,
                creation_time: 5,
                image: "AfterFX.exe".into(),
            },
            ".",
            empty,
        );
        assert!(backend.ping().is_err());
    }
}
