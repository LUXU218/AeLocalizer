//! Stable boundary between AeLocalizer's business layer and localization
//! engines.
//!
//! Phase 0 keeps the verified Python/Frida guard as the default backend and
//! only exposes its control protocol through this interface. A future native
//! Frida host can implement the same trait without changing UI code. Nothing
//! here starts, stops or replaces an engine.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL: &str = "aeloc-managed-guard/1";
pub const CONTROL_VERSION: u64 = 1;
pub const MAX_STATUS_BYTES: u64 = 1 << 20;
const RENAME_ATTEMPTS: usize = 40;
const RENAME_DELAY: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EngineMode {
    On,
    Off,
    Init,
    Stop,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostIdentity {
    pub pid: u32,
    pub ctime: u64,
    pub image: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ControlRequest {
    pub protocol: String,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub request_id: String,
    pub host: HostIdentity,
    pub mode: EngineMode,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct EngineStatus {
    pub protocol: String,
    pub control_version: u64,
    pub control_ready: bool,
    pub language_ready: bool,
    pub ready: bool,
    pub phase: String,
    pub mode: String,
    pub state: String,
    pub runtime_pid: Option<u32>,
    pub runtime_ctime: Option<u64>,
    pub host: Option<HostIdentity>,
    pub request_id: String,
    pub generation: u64,
    pub ack_gen: u64,
    pub applied_gen: u64,
    pub pending: bool,
    pub error: Option<String>,
    pub session_lost: bool,
    pub updated: Option<f64>,
    pub extra: BTreeMap<String, Value>,
}

impl EngineStatus {
    /// Whether the guard currently reports an active, ready session.
    pub fn running(&self) -> bool {
        self.ready && self.mode == "on"
    }

    pub fn summary(&self) -> String {
        let mut text = format!(
            "{} · {} · 模式 {} · {}",
            self.protocol, self.phase, self.mode, self.state
        );
        if !self.language_ready {
            text.push_str(" · 语言未就绪");
        }
        if let Some(error) = self.error.as_deref().filter(|error| !error.is_empty()) {
            text.push_str(" · ");
            text.push_str(error);
        }
        text
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("读取引擎状态失败：{0}")]
    Io(#[from] io::Error),
    #[error("引擎状态文件过大")]
    Oversized,
    #[error("JSON 处理失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("引擎控制协议不匹配：{0}")]
    Protocol(String),
}

/// Backend contract used by the workbench. Implementations must be read-only
/// until an explicit mode request is made through `request`.
pub trait EngineBackend {
    fn name(&self) -> &'static str;

    fn status(&self) -> Result<Option<EngineStatus>, EngineError>;

    fn request(
        &self,
        mode: EngineMode,
        generation: u64,
        host: &HostIdentity,
    ) -> Result<ControlRequest, EngineError>;

    /// Poll until the guard acknowledges `request_id` and reports control
    /// ready. Returns the latest status on timeout or when none is present.
    fn wait_for_ack(
        &self,
        request_id: &str,
        timeout: Duration,
    ) -> Result<Option<EngineStatus>, EngineError> {
        let deadline = Instant::now() + timeout;
        loop {
            let status = self.status()?;
            if let Some(current) = status.as_ref()
                && current.request_id == request_id
                && current.control_ready
            {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Select the default backend. The verified Python/Frida guard remains the
/// default; an explicitly selected Rust control-plane host is only an opt-in
/// test backend and never changes the UI default.
pub fn backend_for(data_root: impl Into<PathBuf>) -> Box<dyn EngineBackend> {
    let selected = std::env::var("AELOC_ENGINE_BACKEND").ok();
    backend_with(data_root.into(), selected.as_deref())
}

/// Deterministic selection used by tests and embedding. Unknown names fall
/// back to the verified Python guard rather than silently enabling Rust.
pub fn backend_with(data_root: PathBuf, selected: Option<&str>) -> Box<dyn EngineBackend> {
    let rust = selected.is_some_and(|name| {
        matches!(
            name.trim().to_ascii_lowercase().as_str(),
            "rust" | "rust-guard" | "rust-guard-control"
        )
    });
    if rust {
        Box::new(RustGuardBackend::new(data_root))
    } else {
        Box::new(GuardBackend::new(data_root))
    }
}

/// Read/write adapter for the existing Python/Frida managed guard.
#[derive(Clone, Debug)]
pub struct GuardBackend {
    data_root: PathBuf,
}

/// Same control protocol, but names the separately launched Rust guard host.
/// It does not start or replace a process; the caller must own that lifecycle.
#[derive(Clone, Debug)]
pub struct RustGuardBackend {
    inner: GuardBackend,
}

impl RustGuardBackend {
    pub fn new(data_root: impl Into<PathBuf>) -> Self {
        Self {
            inner: GuardBackend::new(data_root),
        }
    }

    pub fn request_channels(
        &self,
        generation: u64,
        host: &HostIdentity,
        language: bool,
        title: bool,
    ) -> Result<ControlRequest, EngineError> {
        let mode = if language || title { EngineMode::On } else { EngineMode::Off };
        let request = self.inner.new_request(mode, generation, host);
        let mut payload = serde_json::to_value(&request)?;
        payload["channels"] = serde_json::json!({"language": language, "title": title});
        self.inner.publish(&payload)?;
        Ok(request)
    }
}

impl EngineBackend for RustGuardBackend {
    fn name(&self) -> &'static str {
        "rust-guard-control"
    }

    fn status(&self) -> Result<Option<EngineStatus>, EngineError> {
        self.inner.status()
    }

    fn request(
        &self,
        mode: EngineMode,
        generation: u64,
        host: &HostIdentity,
    ) -> Result<ControlRequest, EngineError> {
        self.inner.request(mode, generation, host)
    }
}

impl GuardBackend {
    pub fn new(data_root: impl Into<PathBuf>) -> Self {
        Self {
            data_root: data_root.into(),
        }
    }

    pub fn control_dir(&self) -> PathBuf {
        self.data_root.join("guard_runtime").join("control")
    }

    pub fn status_path(&self) -> PathBuf {
        self.control_dir().join("status.json")
    }

    pub fn request_path(&self) -> PathBuf {
        self.control_dir().join("request.json")
    }

    fn read_status_value(&self) -> Result<Option<GuardStatus>, EngineError> {
        let path = self.status_path();
        let Some(raw) = read_shared(&path)? else {
            return Ok(None);
        };
        let status: GuardStatus = serde_json::from_slice(&raw)?;
        if status.protocol != PROTOCOL {
            return Err(EngineError::Protocol(status.protocol));
        }
        Ok(Some(status))
    }

    fn new_request(
        &self,
        mode: EngineMode,
        generation: u64,
        host: &HostIdentity,
    ) -> ControlRequest {
        ControlRequest {
            protocol: PROTOCOL.to_owned(),
            generation,
            request_id: new_request_id(),
            host: host.clone(),
            mode,
        }
    }

    fn publish(&self, request: &impl Serialize) -> Result<(), EngineError> {
        let path = self.request_path();
        let payload = serde_json::to_vec(request)?;
        atomic_write(&path, &payload)?;
        Ok(())
    }
}

impl EngineBackend for GuardBackend {
    fn name(&self) -> &'static str {
        "frida-python-guard"
    }

    fn status(&self) -> Result<Option<EngineStatus>, EngineError> {
        Ok(self.read_status_value()?.map(GuardStatus::into_status))
    }

    fn request(
        &self,
        mode: EngineMode,
        generation: u64,
        host: &HostIdentity,
    ) -> Result<ControlRequest, EngineError> {
        let request = self.new_request(mode, generation, host);
        self.publish(&request)?;
        Ok(request)
    }
}

#[derive(Default, Deserialize)]
struct GuardStatus {
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    control_version: u64,
    #[serde(default)]
    control_ready: bool,
    #[serde(default)]
    language_ready: bool,
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    phase: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    runtime_pid: u32,
    #[serde(default)]
    runtime_ctime: u64,
    #[serde(default)]
    host: Value,
    #[serde(default)]
    request_id: String,
    #[serde(default, rename = "gen")]
    generation: u64,
    #[serde(default)]
    ack_gen: u64,
    #[serde(default)]
    applied_gen: u64,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    session_lost: bool,
    #[serde(default)]
    updated: Option<f64>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl GuardStatus {
    fn into_status(self) -> EngineStatus {
        let host = serde_json::from_value::<HostIdentity>(self.host)
            .ok()
            .filter(|host| host.pid > 0);
        EngineStatus {
            protocol: self.protocol,
            control_version: self.control_version,
            control_ready: self.control_ready,
            language_ready: self.language_ready,
            ready: self.ready,
            phase: self.phase,
            mode: self.mode,
            state: self.state,
            runtime_pid: (self.runtime_pid > 0).then_some(self.runtime_pid),
            runtime_ctime: (self.runtime_ctime > 0).then_some(self.runtime_ctime),
            host,
            request_id: self.request_id,
            generation: self.generation,
            ack_gen: self.ack_gen,
            applied_gen: self.applied_gen,
            pending: self.pending,
            error: (!self.error.is_empty()).then_some(self.error),
            session_lost: self.session_lost,
            updated: self.updated,
            extra: self.extra,
        }
    }
}

fn read_shared(path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_STATUS_BYTES => return Err(EngineError::Oversized),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(EngineError::Io(error)),
    }
    for attempt in 0..5 {
        match fs::read(path) {
            Ok(raw) => return Ok(Some(raw)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && attempt < 4 => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(EngineError::Io(error)),
        }
    }
    Err(EngineError::Io(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "引擎状态文件持续被占用",
    )))
}

fn atomic_write(path: &Path, payload: &[u8]) -> Result<(), EngineError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("request.json");
    let temporary = parent.join(format!("{name}.tmp.{}.{}", process::id(), unique_suffix()));
    let result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(payload)?;
        file.sync_all()?;
        drop(file);
        for attempt in 0..RENAME_ATTEMPTS {
            match fs::rename(&temporary, path) {
                Ok(()) => return Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists
                    ) && attempt + 1 < RENAME_ATTEMPTS =>
                {
                    std::thread::sleep(RENAME_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "引擎控制请求持续无法写入",
        ))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(EngineError::Io)
}

fn new_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "rust-{}-{nanos}-{}",
        process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn host() -> HostIdentity {
        HostIdentity {
            pid: 4242,
            ctime: 638_000_000_000_000_000,
            image: "C:/Program Files/Adobe/AfterFX.exe".into(),
        }
    }

    fn write_status(root: &Path, value: Value) {
        let path = root.join("guard_runtime/control");
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("status.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn missing_status_returns_none() {
        let root = tempdir().unwrap();
        let backend = GuardBackend::new(root.path());
        assert!(backend.status().unwrap().is_none());
    }

    #[test]
    fn default_factory_keeps_the_verified_guard() {
        let root = tempdir().unwrap();
        assert_eq!(
            backend_with(root.path().to_path_buf(), None).name(),
            "frida-python-guard"
        );
        assert_eq!(
            backend_with(root.path().to_path_buf(), Some("python")).name(),
            "frida-python-guard"
        );
    }

    #[test]
    fn rust_backend_is_explicit_and_shares_the_protocol() {
        let root = tempdir().unwrap();
        for name in ["rust", "rust-guard", "rust-guard-control", "RUST-GUARD"] {
            let backend = backend_with(root.path().to_path_buf(), Some(name));
            assert_eq!(backend.name(), "rust-guard-control", "{name}");
            assert!(backend.status().unwrap().is_none());
        }
        let backend = backend_with(root.path().to_path_buf(), Some("rust-guard"));
        let request = backend.request(EngineMode::On, 8, &host()).unwrap();
        assert_eq!(request.generation, 8);
        assert_eq!(request.mode, EngineMode::On);
    }

    #[test]
    fn reads_status_and_preserves_extra_fields() {
        let root = tempdir().unwrap();
        write_status(
            root.path(),
            json!({
                "protocol": PROTOCOL,
                "control_version": 1,
                "control_ready": true,
                "language_ready": true,
                "phase": "control",
                "ready": true,
                "runtime_pid": 99,
                "runtime_ctime": 123,
                "host": {"pid": 42, "ctime": 7, "image": "AfterFX.exe"},
                "gen": 3,
                "ack_gen": 3,
                "applied_gen": 3,
                "mode": "on",
                "state": "running",
                "pending": false,
                "error": "",
                "session_lost": false,
                "request_id": "req-1",
                "updated": 1.5,
                "draw_stats": {"hooks": 2},
            }),
        );
        let status = GuardBackend::new(root.path()).status().unwrap().unwrap();
        assert!(status.running());
        assert_eq!(status.runtime_pid, Some(99));
        assert_eq!(status.host.as_ref().unwrap().pid, 42);
        assert_eq!(status.extra["draw_stats"]["hooks"], 2);
        assert!(status.summary().contains("running"));
    }

    #[test]
    fn malformed_status_is_reported() {
        let root = tempdir().unwrap();
        let path = root.path().join("guard_runtime/control");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("status.json"), b"{ broken").unwrap();
        let error = GuardBackend::new(root.path()).status().unwrap_err();
        assert!(matches!(error, EngineError::Json(_)));
    }

    #[test]
    fn protocol_mismatch_is_rejected() {
        let root = tempdir().unwrap();
        write_status(root.path(), json!({"protocol": "other/9"}));
        let error = GuardBackend::new(root.path()).status().unwrap_err();
        assert!(matches!(error, EngineError::Protocol(_)));
    }

    #[test]
    fn request_is_written_atomically_and_round_trips() {
        let root = tempdir().unwrap();
        let backend = GuardBackend::new(root.path());
        let request = backend.request(EngineMode::On, 7, &host()).unwrap();
        assert_eq!(request.protocol, PROTOCOL);
        assert_eq!(request.generation, 7);
        assert_eq!(request.mode, EngineMode::On);
        assert!(request.request_id.starts_with("rust-"));
        let raw = fs::read(backend.request_path()).unwrap();
        let decoded: ControlRequest = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, request);
        let wire: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(wire["gen"], 7);
        assert_eq!(wire["mode"], "on");
        assert!(wire.get("generation").is_none());
        let leftovers: Vec<_> = fs::read_dir(backend.control_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn wait_for_ack_matches_the_request_id() {
        let root = tempdir().unwrap();
        write_status(
            root.path(),
            json!({
                "protocol": PROTOCOL,
                "control_ready": true,
                "request_id": "req-9",
                "mode": "on",
            }),
        );
        let status = GuardBackend::new(root.path())
            .wait_for_ack("req-9", Duration::ZERO)
            .unwrap()
            .unwrap();
        assert_eq!(status.request_id, "req-9");
        let other = GuardBackend::new(root.path())
            .wait_for_ack("req-other", Duration::ZERO)
            .unwrap()
            .unwrap();
        assert_eq!(other.request_id, "req-9");
    }
}
