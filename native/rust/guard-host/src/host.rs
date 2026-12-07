//! Control-plane host loop.
//!
//! This is the process/persistence half of the managed guard: it owns the
//! single-instance lock, atomic request/status files, host session identity,
//! dictionary refresh and stop drain. The Frida paint/popup implementation is
//! supplied through `LanguagePort`; the built-in port deliberately reports
//! unavailable rather than pretending a localized session is ready.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use aelocalizer_guard_core::{
    EngineMode, HostIdentity, HostProbe, HostStatus, ProductionProbe,
    capture::{clear_capture, write_capture},
    control::ControlState,
    identity::process_identity,
    mapping::{Mapping, MappingLoader},
};
use aelocalizer_popup_session::CapturedPopupDefinition;
use serde_json::{Value, json};

use crate::io::{
    ControlPaths, read_json, read_json_with_modified, remove_if_exists, write_json, write_text,
};
use crate::language::FridaGuardLanguage;
use crate::mutex::NamedMutex;

const POLL_INTERVAL: Duration = Duration::from_millis(150);
const STATUS_INTERVAL: Duration = Duration::from_secs(1);
const CAPTURE_INTERVAL: Duration = Duration::from_secs(1);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(1);
const STOP_RETRY_INTERVAL: Duration = Duration::from_millis(150);
const CONTROL_READY: bool = true;

fn unverified_popup_diag() -> Value {
    json!({
        "backend": "rust-frida-agent",
        "phase": "unsupported",
        "error": "popup-layout-unverified",
        "restore_pending": false,
        "written": 0,
    })
}

pub const EXIT_LOCKED: i32 = 4;
pub const EXIT_IDENTITY: i32 = 3;
pub const EXIT_LOCK_WRITE: i32 = 2;
pub const EXIT_STATUS_WRITE: i32 = 5;

#[derive(Clone, Debug)]
pub struct HostConfig {
    pub paths: ControlPaths,
    pub language_agent: Option<PathBuf>,
    pub popup_enabled: bool,
    pub title_enabled: bool,
}

impl HostConfig {
    pub fn new(data_root: impl Into<PathBuf>, engine_dict: Option<PathBuf>) -> Self {
        Self {
            paths: ControlPaths::new(data_root, engine_dict),
            language_agent: None,
            popup_enabled: false,
            title_enabled: false,
        }
    }

    pub fn from_env() -> io::Result<Self> {
        let data_root = match std::env::var_os("AELOC_DATA_ROOT") {
            Some(value) if !value.is_empty() => PathBuf::from(value),
            _ => {
                let base = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set")
                    })?;
                base.join("AeLocalizer")
            }
        };
        let engine_dict = std::env::var_os("AELOC_ENGINE_DICT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let mut config = Self::new(data_root, engine_dict);
        config.language_agent = std::env::var_os("AELOC_LANGUAGE_AGENT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        config.popup_enabled = std::env::var("AELOC_POPUP_BACKEND")
            .ok()
            .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "rust" | "native"));
        config.title_enabled = std::env::var("AELOC_TITLE_BACKEND")
            .ok()
            .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "rust" | "native"));
        Ok(config)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LanguageOutcome {
    pub ready: bool,
    pub error: String,
}

impl LanguageOutcome {
    pub fn ready() -> Self {
        Self {
            ready: true,
            error: String::new(),
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            ready: false,
            error: detail.into(),
        }
    }
}

/// The language/runtime seam. The Frida transport is connected through
/// `crate::language::FridaGuardLanguage`; tests inject deterministic ports.
pub trait LanguagePort: Send {
    fn set_profile_probe(&mut self, _on: bool) {}

    fn apply(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> LanguageOutcome;
    fn refresh(&mut self, mode: &str, generation: u64, mapping: &Mapping) -> LanguageOutcome;
    fn diagnostics(&mut self) -> Value {
        json!({})
    }
    fn observe(&mut self) -> Value {
        Value::Null
    }
    /// True after the Frida session itself is lost (not a transient RPC
    /// degradation). The popup channel is restored before the next attach.
    fn lost(&self) -> bool {
        false
    }
    /// Read-only visible activity stream hints reported by the language agent.
    fn popup_streams(&self) -> Vec<u64> {
        Vec::new()
    }
    fn typed_popup_supported(&self) -> bool {
        true
    }
    /// Return true only after every native write has been restored/released.
    fn close(&mut self) -> bool;
}

#[derive(Clone, Debug)]
pub struct PopupOutcome {
    pub ready: bool,
    pub error: String,
    pub phase: String,
    pub restore_unknown: bool,
    pub diag: Value,
}

#[derive(Clone, Debug)]
pub struct TitleOutcome {
    pub ready: bool,
    pub error: String,
    pub phase: String,
    pub restore_unknown: bool,
    pub diag: Value,
}

impl TitleOutcome {
    pub fn disabled() -> Self {
        Self {
            ready: true,
            error: String::new(),
            phase: "off".into(),
            restore_unknown: false,
            diag: json!({"backend": "rust-frida-title", "phase": "off"}),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveryOutcome {
    pub available: bool,
    pub pending: bool,
    pub rows_pending: bool,
    pub error: String,
    pub diag: Value,
}

impl DiscoveryOutcome {
    pub fn unsupported() -> Self {
        Self {
            available: false,
            pending: false,
            rows_pending: false,
            error: String::new(),
            diag: Value::Null,
        }
    }
}

/// Optional Rust effect-title owner backed by the shared production agent.
/// `None` keeps Python as the only title owner.
pub trait TitlePort: Send {
    fn apply(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> TitleOutcome;
    fn refresh(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> TitleOutcome;
    fn status(&self, mode: &str) -> TitleOutcome;
    /// Return true only after translated captions are restored and the hook is
    /// released. A pending restore must keep the shared script loaded.
    fn close(&mut self) -> bool;
    fn session_lost(&mut self, host_alive: bool) -> bool;
    fn needs_restore(&self) -> bool;
    fn diagnostics(&self) -> Value;
}

/// Optional native popup session owned by the same guard loop as the
/// language session. `None` means the Python backend remains the popup owner.
pub trait PopupPort: Send {
    fn prepare_on(&mut self, _host: &HostIdentity) {}

    fn prepare_known_on(&mut self, _host: &HostIdentity, _streams: &[u64]) {}

    fn set_visible_streams(&mut self, _streams: Vec<u64>) {}

    fn apply(&mut self, mode: &str, host: &HostIdentity, generation: u64) -> PopupOutcome;
    fn refresh(&mut self, mode: &str, host: &HostIdentity, generation: u64) -> PopupOutcome;
    fn status(&self, mode: &str) -> PopupOutcome;
    fn close(&mut self) -> bool;
    fn session_lost(&mut self, host_alive: bool) -> bool;
    fn needs_restore(&self) -> bool;
    fn diagnostics(&self) -> Value;
    fn capture_definitions(&self, _host: &HostIdentity) -> Vec<CapturedPopupDefinition> {
        Vec::new()
    }
    /// Advance read-only parameter discovery. The default means this popup
    /// port has no discovery channel; it must not be interpreted as an error.
    fn discover(&mut self, _host: &HostIdentity, _streams: &[u64]) -> DiscoveryOutcome {
        DiscoveryOutcome::unsupported()
    }
}

/// Safe default until the Frida/native language implementation is connected.
pub struct UnavailableLanguage;

impl LanguagePort for UnavailableLanguage {
    fn apply(
        &mut self,
        _mode: &str,
        _host: &HostIdentity,
        _generation: u64,
        _mapping: &Mapping,
    ) -> LanguageOutcome {
        LanguageOutcome::unavailable("rust-language-not-connected")
    }

    fn refresh(&mut self, _mode: &str, _generation: u64, _mapping: &Mapping) -> LanguageOutcome {
        LanguageOutcome::unavailable("rust-language-not-connected")
    }

    fn close(&mut self) -> bool {
        true
    }
}

#[derive(Clone, Debug)]
pub struct HostExit {
    pub code: i32,
    pub message: String,
}

impl HostExit {
    fn ok(message: impl Into<String>) -> Self {
        Self {
            code: 0,
            message: message.into(),
        }
    }

    fn error(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

struct LockGuard {
    paths: ControlPaths,
    token: String,
}

impl LockGuard {
    fn write(paths: &ControlPaths, own: &HostIdentity) -> io::Result<Self> {
        fs::create_dir_all(&paths.out)?;
        fs::create_dir_all(&paths.control)?;
        let token = format!(
            "{}|{}|{:x}-{}",
            own.pid,
            own.ctime,
            unix_nanos(),
            std::process::id()
        );
        write_text(&paths.lock, own.pid.to_string().as_bytes()).map_err(io::Error::other)?;
        write_json(
            &paths.lock_id,
            &json!({
                "protocol": aelocalizer_guard_core::PROTOCOL,
                "pid": own.pid,
                "ctime": own.ctime,
                "image": own.image,
                "token": token,
                "created": unix_seconds(),
            }),
        )
        .map_err(|error| {
            remove_if_exists(&paths.lock);
            io::Error::other(error)
        })?;
        Ok(Self {
            paths: paths.clone(),
            token,
        })
    }

    fn touch(&self) {
        let now = SystemTime::now();
        for path in [&self.paths.lock, &self.paths.lock_id] {
            if let Ok(file) = OpenOptions::new().write(true).open(path) {
                let _ = file.set_modified(now);
            }
        }
    }

    fn owns_sidecar(&self) -> bool {
        read_json(&self.paths.lock_id)
            .ok()
            .flatten()
            .and_then(|value| {
                value
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|token| token == self.token)
    }

    fn release(&self) {
        if self.owns_sidecar() {
            remove_if_exists(&self.paths.lock);
            remove_if_exists(&self.paths.lock_id);
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(PartialEq, Eq)]
struct CaptureStamp {
    draw_revision: u64,
    popup_display_only: bool,
    host: HostIdentity,
    definitions: Vec<CapturedPopupDefinition>,
}

fn merge_capture_definitions(
    observation: &mut Value,
    definitions: &[CapturedPopupDefinition],
    mapping: &Mapping,
    popup_display_only: bool,
) {
    let mut scopes = match std::mem::take(&mut observation["scopes"]) {
        Value::Array(scopes) => scopes,
        _ => Vec::new(),
    };
    let mut known = BTreeSet::new();
    for row in scopes.iter_mut().filter_map(Value::as_object_mut) {
        row.insert("source".into(), json!("paint"));
        if let (Some(effect), Some(parameter), Some(label)) = (
            row.get("effect").and_then(Value::as_str),
            row.get("parameter").and_then(Value::as_str),
            row.get("en").and_then(Value::as_str),
        ) {
            known.insert((effect.to_owned(), parameter.to_owned(), label.to_owned()));
        }
    }
    let mut missing = match std::mem::take(&mut observation["enum_seen"]) {
        Value::Object(missing) => missing,
        _ => serde_json::Map::new(),
    };
    let definitions: Vec<_> = definitions
        .iter()
        .cloned()
        .map(|mut definition| {
            // Saving longer display labels is safe only after this agent proved
            // the original options for the same effect and parameter in a menu.
            definition.display_only = popup_display_only
                && definition.options.iter().all(|option| {
                    known.contains(&(
                        definition.effect.clone(),
                        definition.parameter.clone(),
                        option.trim().to_owned(),
                    ))
                });
            definition
        })
        .collect();
    for definition in &definitions {
        for option in &definition.options {
            let label = option.trim();
            if label.is_empty() {
                continue;
            }
            if scopes.len() < 3000
                && known.insert((
                    definition.effect.clone(),
                    definition.parameter.clone(),
                    label.to_owned(),
                ))
            {
                scopes.push(json!({
                    "effect": definition.effect, "parameter": definition.parameter,
                    "en": label, "source": "definition",
                }));
            }
            let normalized = label.split_whitespace().collect::<Vec<_>>().join(" ");
            if !mapping.contains_key(&normalized)
                && !normalized
                    .chars()
                    .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
            {
                missing.entry(normalized).or_insert(json!(1));
            }
        }
    }
    observation["scopes"] = Value::Array(scopes);
    observation["enum_seen"] = Value::Object(missing);
    observation["popup_definitions"] = json!(definitions);
}

struct StopTiming {
    started: Instant,
    source: &'static str,
    generation: Option<u64>,
    file_age: Option<Duration>,
    attempts: u64,
    restore: Duration,
    title_close: Duration,
    popup_close: Duration,
    language_close: Duration,
}

pub struct GuardHost {
    config: HostConfig,
    probe: Arc<dyn HostProbe>,
    // Field order is teardown order: the title owner restores captions first,
    // then the popup owner restores text, before the shared language script is
    // unloaded.
    title: Option<Box<dyn TitlePort>>,
    popup: Option<Box<dyn PopupPort>>,
    language: Box<dyn LanguagePort>,
    state: ControlState,
    mapping: MappingLoader,
    recovery_host: Option<HostIdentity>,
    own: HostIdentity,
    _mutex: NamedMutex,
    lock: LockGuard,
    last_request: Option<Value>,
    request_timing: Value,
    last_status: Instant,
    last_capture: Instant,
    last_discovery: Option<Instant>,
    last_capture_stamp: Option<CaptureStamp>,
    discovery_pending: bool,
    language_ready_only: bool,
    stop_timing: Option<StopTiming>,
    stopped: bool,
}

impl GuardHost {
    pub fn new(
        config: HostConfig,
        probe: Arc<dyn HostProbe>,
        language: Box<dyn LanguagePort>,
    ) -> Result<Self, HostExit> {
        Self::new_with_popup(config, probe, language, None)
    }

    pub fn new_with_popup(
        config: HostConfig,
        probe: Arc<dyn HostProbe>,
        language: Box<dyn LanguagePort>,
        popup: Option<Box<dyn PopupPort>>,
    ) -> Result<Self, HostExit> {
        Self::new_with_ports(config, probe, None, language, popup)
    }

    pub fn new_with_ports(
        config: HostConfig,
        probe: Arc<dyn HostProbe>,
        title: Option<Box<dyn TitlePort>>,
        language: Box<dyn LanguagePort>,
        popup: Option<Box<dyn PopupPort>>,
    ) -> Result<Self, HostExit> {
        let mutex = NamedMutex::acquire(&config.paths.data_root).ok_or_else(|| {
            HostExit::error(
                EXIT_LOCKED,
                "another managed guard (including a legacy guard) owns this data root",
            )
        })?;
        config.paths.ensure_directories().map_err(|error| {
            HostExit::error(EXIT_LOCK_WRITE, format!("create runtime dirs: {error}"))
        })?;
        clear_capture(&config.paths.out);
        let own = process_identity(std::process::id())
            .ok()
            .flatten()
            .ok_or_else(|| HostExit::error(EXIT_IDENTITY, "cannot read own process identity"))?;
        if own.ctime == 0 {
            return Err(HostExit::error(EXIT_IDENTITY, "own creation time is zero"));
        }
        let lock = LockGuard::write(&config.paths, &own).map_err(|error| {
            HostExit::error(EXIT_LOCK_WRITE, format!("write guard lock: {error}"))
        })?;
        let mut state = ControlState::new(probe.clone());
        let recovery_host = if title.is_some() || popup.is_some() {
            read_json(&config.paths.status)
                .ok()
                .flatten()
                .and_then(|previous| {
                    let saved = previous.get("native_recovery_host").or_else(|| {
                        // Earlier opt-in guards recorded the target as part of
                        // their last applied status.
                        (previous["mode"] == "on"
                            && (previous["title_enabled"] == true
                                || previous["popup_diag"]["backend"] == "rust-frida-agent"))
                            .then(|| &previous["host"])
                    })?;
                    serde_json::from_value::<HostIdentity>(saved.clone())
                        .ok()
                        .filter(|host| host.pid != 0 && host.ctime != 0 && !host.image.is_empty())
                })
        } else {
            None
        };
        if let Some(host) = recovery_host.as_ref() {
            state.session = ControlState::host_key(host);
            state.host = Some(host.clone());
        }
        state.mode = "off".to_owned();
        state.state = "ready".to_owned();
        state.title_enabled = title.is_some();
        state.title_ready = title.is_none() || recovery_host.is_none();
        Ok(Self {
            mapping: MappingLoader::new(config.paths.engine_dict.clone()),
            config,
            probe,
            title,
            language,
            popup,
            state,
            recovery_host,
            own,
            _mutex: mutex,
            lock,
            last_request: None,
            request_timing: Value::Null,
            last_status: Instant::now(),
            last_capture: Instant::now(),
            last_discovery: None,
            last_capture_stamp: None,
            discovery_pending: false,
            language_ready_only: false,
            stop_timing: None,
            stopped: false,
        })
    }

    pub fn with_production_language(config: HostConfig) -> Result<Self, HostExit> {
        let slot = aelocalizer_popup_session::rpc_slot();
        let popup: Option<Box<dyn PopupPort>> = config.popup_enabled.then(|| {
            Box::new(crate::popup::NativePopupPort::with_rpc(
                &config,
                slot.clone(),
            )) as Box<dyn PopupPort>
        });
        let title: Option<Box<dyn TitlePort>> = config.title_enabled.then(|| {
            Box::new(crate::title::NativeTitlePort::with_rpc(
                &config,
                slot.clone(),
            )) as Box<dyn TitlePort>
        });
        let language = FridaGuardLanguage::production_with_slot(&config, slot);
        Self::new_with_ports(
            config,
            Arc::new(ProductionProbe),
            title,
            Box::new(language),
            popup,
        )
    }

    pub fn status(&self) -> Value {
        self.status_with_ready(CONTROL_READY)
    }

    fn status_with_ready(&self, ready: bool) -> Value {
        let mut status = self.state.status(self.own.pid, self.own.ctime, ready);
        status["backend"] = json!("rust");
        if self.title.is_some() || self.popup.is_some() {
            // A null owner distinguishes an unarmed request from older
            // statuses that recorded the AE identity only in "host".
            status["native_recovery_host"] = json!(self.recovery_host);
        }
        if !self.request_timing.is_null() {
            status["request_timing"] = self.request_timing.clone();
        }
        if let Some(stop) = &self.stop_timing {
            status["stop_timing"] = json!({
                "source": stop.source,
                "generation": stop.generation,
                "file_age_us": stop.file_age.map(|age| age.as_micros()),
                "elapsed_us": stop.started.elapsed().as_micros(),
                "attempts": stop.attempts,
                "recorded_restore_us": stop.restore.as_micros(),
                "title_close_us": stop.title_close.as_micros(),
                "popup_close_us": stop.popup_close.as_micros(),
                "language_close_us": stop.language_close.as_micros(),
            });
        }
        status
    }

    pub fn paths(&self) -> &ControlPaths {
        &self.config.paths
    }

    pub fn run(mut self) -> HostExit {
        if let Err(error) = self.publish(true) {
            self.log(&format!("cannot publish initial ready status: {error}"));
            self.lock.release();
            return HostExit::error(EXIT_STATUS_WRITE, "cannot publish initial ready status");
        }
        self.log(&format!(
            "managed control ready pid={} popup={} title={}",
            self.own.pid,
            if self.popup.is_some() {
                "rust"
            } else {
                "python"
            },
            if self.title.is_some() {
                "rust"
            } else {
                "python"
            }
        ));

        while !self.stopped {
            if self.stop_timing.is_some() {
                self.step_shutdown();
                continue;
            }
            if self.config.paths.stop_flag.exists() {
                let stamp = fs::metadata(&self.config.paths.stop_flag)
                    .and_then(|meta| meta.modified())
                    .ok();
                remove_if_exists(&self.config.paths.stop_flag);
                self.begin_stop("flag", None, stamp);
                continue;
            }
            let tick = Instant::now();
            self.check_session_loss();
            self.process_request();
            self.poll_language();
            self.poll_popup_discovery();
            self.publish_periodically();
            self.capture_periodically();
            thread::sleep(POLL_INTERVAL.saturating_sub(tick.elapsed()));
        }

        self.finish();
        HostExit::ok("managed control exit")
    }

    fn check_session_loss(&mut self) {
        let was_lost = self.state.session_lost;
        self.state.mark_session_lost();
        if self.state.session_lost && !was_lost {
            let host_alive = self
                .state
                .host
                .as_ref()
                .is_some_and(|host| self.probe.status(host) == HostStatus::Alive);
            let title_closed = self
                .title
                .as_mut()
                .is_none_or(|title| title.session_lost(host_alive));
            let popup_closed = self
                .popup
                .as_mut()
                .is_none_or(|popup| popup.session_lost(host_alive));
            let language_closed = title_closed && popup_closed && self.language.close();
            if !language_closed || !popup_closed || !title_closed {
                self.log("session loss left a native write pending");
            }
            if !host_alive && self.recovery_host.as_ref() == self.state.host.as_ref() {
                self.recovery_host = None;
            }
            self.language_ready_only = false;
            self.state.title_ready = self.title.is_none();
            self.state.title_phase = "session-lost".to_owned();
            self.state.title_restore_unknown = self
                .title
                .as_ref()
                .is_some_and(|title| title.needs_restore());
            self.discovery_pending = false;
            self.last_discovery = None;
            self.sync_diagnostics();
            let _ = self.publish(true);
        }
    }

    fn process_request(&mut self) {
        let (request, modified) = match read_json_with_modified(&self.config.paths.request) {
            Ok(Some(document)) => document,
            Ok(None) => return,
            Err(error) => {
                if self.last_request.as_ref() != Some(&Value::Null) {
                    self.log(&format!("ignore request: {error}"));
                    self.last_request = Some(Value::Null);
                }
                return;
            }
        };
        if self.last_request.as_ref() == Some(&request) {
            return;
        }
        let received = SystemTime::now();
        let handling = Instant::now();
        self.last_request = Some(request.clone());
        let outcome = self.state.handle(&request);
        if outcome.stop_requested {
            self.begin_stop("request", request["gen"].as_u64(), modified);
            return;
        }
        if !outcome.accepted {
            self.state.error = outcome.error.unwrap_or("request").to_owned();
            self.state.state = "rejected".to_owned();
            self.log(&format!(
                "reject gen={:?} mode={:?} err={}",
                request.get("gen"),
                request.get("mode"),
                self.state.error
            ));
            let _ = self.publish(true);
            return;
        }

        self.state.error.clear();
        let mode = EngineMode::parse(request.get("mode"));
        self.log(&format!(
            "accept gen={:?} mode={}",
            request.get("gen"),
            self.state.mode
        ));
        if !self.state.idempotent
            && matches!(mode, Some(EngineMode::On | EngineMode::Off))
            && self.state.host.is_some()
        {
            // The workbench can stop resending this generation while its
            // effects are pending. Only set_outcomes can advance applied_gen.
            self.request_timing = Value::Null;
            if self.title.is_some() {
                self.state.title_ready = false;
                self.state.title_phase = "pending".into();
            }
            let ack = Instant::now();
            let _ = self.publish(true);
            let ack_publish_us = ack.elapsed().as_micros();
            self.apply_language();
            if !self.request_timing.is_null() {
                self.request_timing["request_file_age_us"] = json!(
                    modified
                        .and_then(|stamp| received.duration_since(stamp).ok())
                        .map(|age| age.as_micros())
                );
                self.request_timing["received_at_unix_us"] = json!(
                    received
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|age| age.as_micros())
                );
                self.request_timing["ack_publish_us"] = json!(ack_publish_us);
                self.request_timing["request_handling_us"] = json!(handling.elapsed().as_micros());
            }
        }
        let _ = self.publish(true);
    }

    fn record_recovery_host(&mut self, language: &LanguageOutcome) -> bool {
        if !language.ready
            || self.state.mode != "on"
            || self.state.host.is_none()
            || (self.title.is_none() && self.popup.is_none())
            || self.recovery_host == self.state.host
        {
            return true;
        }
        // Reserve the verified target before the title or popup channel writes
        // native text, including when a previously unavailable attach retries.
        let previous = std::mem::replace(&mut self.recovery_host, self.state.host.clone());
        if let Err(error) = self.publish(true) {
            self.recovery_host = previous;
            self.state.mode = "off".into();
            self.state.language_ready = false;
            self.state.pending = true;
            self.language_ready_only = false;
            let _ = self.language.close();
            self.state.error = format!("recovery-host-status:{error}");
            self.log(&self.state.error);
            return false;
        }
        true
    }

    fn refresh_mapping(&mut self) {
        let refreshed = self.mapping.refresh();
        self.state.map_error = if refreshed.ready {
            String::new()
        } else {
            self.mapping.map_error().to_owned()
        };
    }

    fn poll_language(&mut self) {
        if self.state.session_lost {
            return;
        }
        let mode = mode_from_str(&self.state.mode);
        let Some(mode) = mode else {
            return;
        };
        let popup_needs = self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.needs_restore());
        let title_needs = self
            .title
            .as_ref()
            .is_some_and(|title| title.needs_restore());
        let should_poll = self.state.host.is_some()
            && (mode == EngineMode::On
                || (matches!(mode, EngineMode::On | EngineMode::Off)
                    && !self.state.language_ready));
        if (!should_poll && !popup_needs && !title_needs)
            || self.last_status.elapsed() < STATUS_INTERVAL
        {
            return;
        }
        self.refresh_mapping();
        self.language.set_profile_probe(self.state.mode == "on");
        let outcome = if self.language_ready_only {
            self.language.refresh(
                self.state.language_mode(),
                self.state.last_gen,
                self.mapping.mapping(),
            )
        } else {
            let Some(host) = self.state.host.clone() else {
                return;
            };
            self.language.apply(
                self.state.language_mode(),
                &host,
                self.state.last_gen,
                self.mapping.mapping(),
            )
        };
        if !self.record_recovery_host(&outcome) {
            return;
        }
        let title_outcome = self.advance_title(&outcome, false);
        let popup_outcome = self.advance_popup(&outcome, false);
        self.set_outcomes(outcome, title_outcome, popup_outcome);
        self.sync_diagnostics();
        let _ = self.publish(true);
    }

    fn apply_language(&mut self) {
        let Some(host) = self.state.host.clone() else {
            return;
        };
        let stage = Instant::now();
        if self.state.language_mode() == "on"
            && let Some(popup) = &mut self.popup
        {
            popup.prepare_on(&host);
        }
        let prepare_popup_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        self.refresh_mapping();
        let dictionary_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        self.language.set_profile_probe(self.state.mode == "on");
        let outcome = self.language.apply(
            self.state.language_mode(),
            &host,
            self.state.last_gen,
            self.mapping.mapping(),
        );
        let language_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        if !self.record_recovery_host(&outcome) {
            return;
        }
        let recovery_owner_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        if outcome.ready
            && self.state.language_mode() == "on"
            && self.title.is_some()
            && !self.popup_layout_unverified()
            && let Some(popup) = &mut self.popup
        {
            // Only the read-only scan overlaps title handling. Apply still
            // runs on this thread after the title port returns.
            popup.prepare_known_on(&host, &self.language.popup_streams());
        }
        let prepare_known_popup_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        let title_outcome = self.advance_title(&outcome, true);
        let title_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        let popup_outcome = self.advance_popup(&outcome, true);
        let popup_us = stage.elapsed().as_micros();
        let title_timing = title_outcome
            .as_ref()
            .map(|o| &o.diag["timings_us"])
            .cloned();
        let popup_timing = popup_outcome
            .as_ref()
            .map(|o| &o.diag["timings_us"])
            .cloned();
        let stage = Instant::now();
        self.set_outcomes(outcome, title_outcome, popup_outcome);
        self.sync_diagnostics();
        self.request_timing = json!({
            "generation": self.state.last_gen,
            "mode": self.state.mode,
            "prepare_popup_us": prepare_popup_us,
            "dictionary_us": dictionary_us,
            "language_us": language_us,
            "recovery_owner_us": recovery_owner_us,
            "prepare_known_popup_us": prepare_known_popup_us,
            "title_us": title_us,
            "popup_us": popup_us,
            "state_confirmation_us": stage.elapsed().as_micros(),
            "title": title_timing,
            "popup": popup_timing,
        });
    }

    /// Advance the opt-in popup port's read-only parameter discovery.
    ///
    /// Discovery runs read-only. The popup scanner can reuse the parades as
    /// search hints, then validates current owners and bytes before application.
    fn poll_popup_discovery(&mut self) {
        if self.popup.is_none()
            || self.state.session_lost
            || self.state.mode == "stop"
            || self.state.host.is_none()
        {
            self.discovery_pending = false;
            return;
        }
        if self
            .last_discovery
            .is_some_and(|last| last.elapsed() < DISCOVERY_INTERVAL)
        {
            return;
        }
        let Some(host) = self.state.host.clone() else {
            return;
        };
        let streams = self.language.popup_streams();
        let Some(popup) = self.popup.as_mut() else {
            return;
        };
        let outcome = popup.discover(&host, &streams);
        self.last_discovery = Some(Instant::now());
        if !outcome.available {
            self.discovery_pending = false;
            if !outcome.error.is_empty() {
                self.state.discovery_diag = json!({
                    "available": false,
                    "pending": false,
                    "error": outcome.error,
                });
            }
            return;
        }
        self.discovery_pending = outcome.pending;
        self.state.discovery_diag = outcome.diag;
        self.state.rows_pending = outcome.rows_pending;
        self.state.background_discovery_pending =
            outcome.pending || self.state.popup_diag["background_discovery_pending"] == true;
        let _ = self.publish(true);
    }

    fn advance_title(&mut self, language: &LanguageOutcome, apply: bool) -> Option<TitleOutcome> {
        let host = self.state.host.clone()?;
        let mode = self.state.title_mode().to_owned();
        let mapping = self.mapping.mapping();
        let language_lost = self.language.lost();
        let title = self.title.as_mut()?;
        if language_lost {
            let _ = title.session_lost(true);
            return Some(title.status(&mode));
        }
        if mode != "on" && mode != "off" {
            return Some(title.status(&mode));
        }
        if mode == "off" {
            if !apply && !title.needs_restore() {
                let status = title.status(&mode);
                if !language.ready || status.ready {
                    return Some(status);
                }
            }
            // A delayed attach can leave OFF pending without title originals.
            return Some(title.apply(&mode, &host, self.state.last_gen, mapping));
        }
        if language.ready {
            return Some(if apply {
                title.apply(&mode, &host, self.state.last_gen, mapping)
            } else {
                title.refresh(&mode, &host, self.state.last_gen, mapping)
            });
        }
        Some(title.status(&mode))
    }

    fn advance_popup(&mut self, language: &LanguageOutcome, apply: bool) -> Option<PopupOutcome> {
        let host = self.state.host.clone()?;
        let mode = self.state.language_mode().to_owned();
        let language_lost = self.language.lost();
        if language.ready && self.popup_layout_unverified() {
            return Some(PopupOutcome {
                ready: true,
                error: "popup-layout-unverified".into(),
                phase: "unsupported".into(),
                restore_unknown: false,
                diag: unverified_popup_diag(),
            });
        }
        let popup = self.popup.as_mut()?;
        if language_lost {
            let _ = popup.session_lost(true);
            return Some(popup.status(&mode));
        }
        if mode == "off" {
            return Some(if apply || popup.needs_restore() {
                popup.apply(&mode, &host, self.state.last_gen)
            } else {
                popup.refresh(&mode, &host, self.state.last_gen)
            });
        }
        if language.ready {
            popup.set_visible_streams(self.language.popup_streams());
            if !apply {
                let status = popup.status(&mode);
                if status.phase == "failed-restored" || status.phase == "failed-restore-required" {
                    return Some(status);
                }
            }
            return Some(if apply {
                popup.apply(&mode, &host, self.state.last_gen)
            } else {
                popup.refresh(&mode, &host, self.state.last_gen)
            });
        }
        Some(popup.status(&mode))
    }

    fn popup_layout_unverified(&self) -> bool {
        if self.language.typed_popup_supported()
            || self
                .popup
                .as_ref()
                .is_none_or(|popup| popup.needs_restore())
        {
            return false;
        }
        // A previously recorded original takes priority over a channel's
        // current availability. Leave recovery to the existing popup port.
        let baseline = self
            .config
            .paths
            .data_root
            .join(aelocalizer_popup_session::BASELINE_RELATIVE);
        match read_json(&baseline) {
            Ok(None) => true,
            Ok(Some(value)) => value.as_object().is_some_and(serde_json::Map::is_empty),
            Err(_) => false,
        }
    }

    fn set_outcomes(
        &mut self,
        language: LanguageOutcome,
        title: Option<TitleOutcome>,
        popup: Option<PopupOutcome>,
    ) {
        self.language_ready_only = language.ready;
        let popup_ready = popup.as_ref().is_none_or(|popup| popup.ready);
        let title_ready = title.as_ref().is_none_or(|title| title.ready);
        self.state.language_ready = language.ready && popup_ready && title_ready;
        self.state.pending = !self.state.language_ready;
        self.state.phase = if let Some(title) = &title {
            if !title.ready && title.phase.starts_with("failed") {
                format!("title-{}", title.phase)
            } else if title.restore_unknown {
                "title-restore-required".to_owned()
            } else if let Some(popup) = &popup {
                if !popup.ready && popup.phase.starts_with("failed") {
                    popup.phase.clone()
                } else if self.state.language_ready {
                    "language-applied".to_owned()
                } else {
                    "language-syncing".to_owned()
                }
            } else if self.state.language_ready {
                "language-applied".to_owned()
            } else {
                "language-syncing".to_owned()
            }
        } else if let Some(popup) = &popup {
            if !popup.ready && popup.phase.starts_with("failed") {
                popup.phase.clone()
            } else if self.state.language_ready {
                "language-applied".to_owned()
            } else {
                "language-syncing".to_owned()
            }
        } else if self.state.language_ready {
            "language-applied".to_owned()
        } else {
            "language-syncing".to_owned()
        };
        if self.state.language_ready {
            self.state.applied_gen = self.state.last_gen;
            if self.state.mode == "off" && self.recovery_host.as_ref() == self.state.host.as_ref() {
                self.recovery_host = None;
            }
        }
        let mut errors = Vec::new();
        if !language.ready && !language.error.is_empty() {
            errors.push(language.error);
        }
        if let Some(title) = &title {
            if !title.ready && !title.error.is_empty() {
                errors.push(title.error.clone());
            }
            self.apply_title_outcome(title);
        }
        if let Some(popup) = &popup {
            if !popup.ready && !popup.error.is_empty() {
                errors.push(popup.error.clone());
            }
            self.apply_popup_outcome(popup);
        }
        if errors.is_empty() {
            self.state.error.clear();
        } else {
            self.state.error = errors.join("; ");
        }
    }

    fn apply_title_outcome(&mut self, title: &TitleOutcome) {
        self.state.title_enabled = true;
        self.state.title_ready = title.ready;
        self.state.title_error = title.error.clone();
        self.state.title_phase = title.phase.clone();
        self.state.title_restore_unknown = title.restore_unknown;
        self.state.title_diag = title.diag.clone();
    }

    fn apply_popup_outcome(&mut self, popup: &PopupOutcome) {
        self.state.popup_error = popup.error.clone();
        self.state.popup_restore_unknown = popup.restore_unknown;
        self.state.popup_diag = popup.diag.clone();
        if let Some(diag) = popup.diag.as_object() {
            if let Some(pending) = diag.get("rows_pending").and_then(Value::as_bool) {
                self.state.rows_pending = pending;
            }
            if let Some(pending) = diag
                .get("background_discovery_pending")
                .and_then(Value::as_bool)
            {
                self.state.background_discovery_pending = self.discovery_pending || pending;
            }
            self.state.popup_skipped = diag.get("skipped").and_then(Value::as_u64).unwrap_or(0);
            self.state.popup_unsupported = self.state.popup_skipped;
            self.state.popup_reasons = diag.get("reasons").cloned().unwrap_or_else(|| json!({}));
        }
    }

    fn sync_diagnostics(&mut self) {
        let diagnostics = self.language.diagnostics();
        self.state.sync_language_diag(&diagnostics);
        if let Some(popup) = self.popup.as_ref() {
            let diag = if self.popup_layout_unverified() {
                unverified_popup_diag()
            } else {
                popup.diagnostics()
            };
            self.state.popup_diag = diag.clone();
            self.state.popup_error = diag
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            self.state.popup_restore_unknown = diag
                .get("restore_unknown")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| diag["phase"] == "failed-restore-required");
            self.state.popup_skipped = diag.get("skipped").and_then(Value::as_u64).unwrap_or(0);
            self.state.popup_unsupported = self.state.popup_skipped;
            self.state.popup_reasons = diag.get("reasons").cloned().unwrap_or_else(|| json!({}));
        }
        if let Some(title) = self.title.as_ref() {
            let diag = title.diagnostics();
            self.state.title_diag = diag.clone();
            self.state.title_phase = diag
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned();
            self.state.title_error = diag
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            self.state.title_restore_unknown = diag
                .get("restore_unknown")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        if self.discovery_pending {
            self.state.background_discovery_pending = true;
        }
    }

    fn publish_periodically(&mut self) {
        if self.last_status.elapsed() < STATUS_INTERVAL {
            return;
        }
        self.lock.touch();
        let _ = self.publish(true);
    }

    fn publish(&mut self, ready: bool) -> Result<(), crate::io::ControlIoError> {
        let status = self.status_with_ready(ready);
        write_json(&self.config.paths.status, &status)?;
        self.last_status = Instant::now();
        Ok(())
    }

    fn capture_periodically(&mut self) {
        if self.last_capture.elapsed() < CAPTURE_INTERVAL {
            return;
        }
        self.last_capture = Instant::now();
        if self.state.session_lost || self.language.lost() {
            if self.last_capture_stamp.take().is_some() {
                clear_capture(&self.config.paths.out);
            }
            return;
        }
        let Some(host) = self.state.host.as_ref() else {
            return;
        };
        let forced = self.config.paths.dump_now.exists();
        if forced {
            remove_if_exists(&self.config.paths.dump_now);
        }
        let diagnostics = self.language.diagnostics();
        let draw = &diagnostics["draw"];
        let stamp = CaptureStamp {
            draw_revision: draw["seen_rev"].as_u64().unwrap_or(0),
            popup_display_only: self.state.language_mode() == "on"
                && draw["popup_display_only"].as_bool() == Some(true),
            host: host.clone(),
            definitions: self
                .popup
                .as_ref()
                .map_or_else(Vec::new, |popup| popup.capture_definitions(host)),
        };
        if !forced && self.last_capture_stamp.as_ref() == Some(&stamp) {
            return;
        }
        let mut observation = self.language.observe();
        if observation.get("host") != Some(&json!(host)) {
            return;
        }
        merge_capture_definitions(
            &mut observation,
            &stamp.definitions,
            self.mapping.mapping(),
            stamp.popup_display_only,
        );
        match write_capture(&self.config.paths.out, &observation) {
            Ok(()) => self.last_capture_stamp = Some(stamp),
            Err(error) => self.log(&format!("capture publish failed: {error}")),
        }
    }

    fn begin_stop(
        &mut self,
        source: &'static str,
        generation: Option<u64>,
        modified: Option<SystemTime>,
    ) {
        self.stop_timing = Some(StopTiming {
            started: Instant::now(),
            source,
            generation,
            file_age: modified.and_then(|time| time.elapsed().ok()),
            attempts: 0,
            restore: Duration::ZERO,
            title_close: Duration::ZERO,
            popup_close: Duration::ZERO,
            language_close: Duration::ZERO,
        });
        self.language.set_profile_probe(false);
        self.state.language_requested = false;
        self.state.title_requested = false;
        self.state.mode = "stop".to_owned();
        self.state.state = "stopping".to_owned();
        self.state.phase = "stopping".to_owned();
        self.state.language_ready = false;
        self.state.title_ready = self.title.is_none();
        self.state.title_restore_unknown = self
            .title
            .as_ref()
            .is_some_and(|title| title.needs_restore());
        self.state.pending = true;
        self.state.rows_pending = false;
        self.state.background_discovery_pending = false;
        self.state.discovery_diag = json!({});
        self.discovery_pending = false;
        self.last_discovery = None;
        let _ = self.publish(true);
    }

    fn step_shutdown(&mut self) {
        if self.prepare_shutdown() {
            self.state.effect_restore_pending = false;
            self.stopped = true;
            return;
        }
        self.state.effect_restore_pending = true;
        self.state.mode = "stop".to_owned();
        self.state.state = "stopping".to_owned();
        self.state.phase = "stopping".to_owned();
        self.state.pending = true;
        let _ = self.publish(true);
        thread::sleep(STOP_RETRY_INTERVAL);
    }

    fn prepare_shutdown(&mut self) -> bool {
        let host_dead = self
            .state
            .host
            .as_ref()
            .is_some_and(|host| self.probe.status(host) == HostStatus::Dead);
        if host_dead && self.recovery_host.is_none() {
            // OFF can clear the journal owner while the script and its ports
            // stay attached. STOP must drop those bindings if AE then exits.
            self.discard_exited_target();
        }
        let start = Instant::now();
        let restored = self.restore_recorded_host();
        let timing = self.stop_timing.as_mut().expect("shutdown was started");
        timing.attempts += 1;
        timing.restore += start.elapsed();
        if !restored {
            self.sync_diagnostics();
            return false;
        }
        // Restore title captions and popup text through the agent while it is
        // still loaded, then release the shared language script.
        let start = Instant::now();
        let title_ready = self.title.as_mut().is_none_or(|title| title.close());
        timing.title_close += start.elapsed();
        let start = Instant::now();
        let popup_ready = self.popup.as_mut().is_none_or(|popup| popup.close());
        timing.popup_close += start.elapsed();
        // Keep the shared script loaded while a restore is still pending;
        // releasing it first would make the retry impossible.
        let language_ready = title_ready && popup_ready && {
            let start = Instant::now();
            let closed = self.language.close();
            timing.language_close += start.elapsed();
            closed
        };
        self.sync_diagnostics();
        language_ready && popup_ready && title_ready
            || (host_dead
                && self
                    .title
                    .as_ref()
                    .is_none_or(|title| !title.needs_restore())
                && self
                    .popup
                    .as_ref()
                    .is_none_or(|popup| !popup.needs_restore()))
    }

    fn discard_exited_target(&mut self) {
        if let Some(title) = self.title.as_mut() {
            title.session_lost(false);
        }
        if let Some(popup) = self.popup.as_mut() {
            popup.session_lost(false);
        }
    }

    fn restore_recorded_host(&mut self) -> bool {
        let Some(host) = self.recovery_host.clone() else {
            return true;
        };
        match self.probe.status(&host) {
            HostStatus::Unknown => {
                self.state.error = "recovery-host-unverified".into();
                return false;
            }
            HostStatus::Dead => self.discard_exited_target(),
            HostStatus::Alive => {
                self.refresh_mapping();
                let generation = self.state.last_gen;
                let mapping = self.mapping.mapping();
                let language = self.language.apply("off", &host, generation, mapping);
                if !language.ready {
                    self.state.error = language.error;
                    return false;
                }
                let title = self
                    .title
                    .as_mut()
                    .map(|title| title.apply("off", &host, generation, mapping));
                let popup = if self.popup_layout_unverified() {
                    None
                } else {
                    self.popup
                        .as_mut()
                        .map(|popup| popup.apply("off", &host, generation))
                };
                if let Some(outcome) = title.filter(|outcome| !outcome.ready) {
                    self.state.error = outcome.error;
                    return false;
                }
                if let Some(outcome) = popup.filter(|outcome| !outcome.ready) {
                    self.state.error = outcome.error;
                    return false;
                }
            }
        }
        self.recovery_host = None;
        self.state.error.clear();
        true
    }

    fn finish(&mut self) {
        let mut status = self.status_with_ready(false);
        let title_ready = self
            .title
            .as_ref()
            .is_none_or(|title| !title.needs_restore());
        let title_restore_unknown = self
            .title
            .as_ref()
            .is_some_and(|title| title.needs_restore());
        if let Some(object) = status.as_object_mut() {
            object.insert("mode".to_owned(), json!("stop"));
            object.insert("state".to_owned(), json!("stopped"));
            object.insert("phase".to_owned(), json!("control"));
            object.insert("pending".to_owned(), json!(false));
            object.insert("language_ready".to_owned(), json!(false));
            object.insert("title_ready".to_owned(), json!(title_ready));
            object.insert(
                "title_restore_unknown".to_owned(),
                json!(title_restore_unknown),
            );
            object.insert("rows_pending".to_owned(), json!(false));
            object.insert("background_discovery_pending".to_owned(), json!(false));
        }
        if let Err(error) = write_json(&self.config.paths.status, &status) {
            self.log(&format!("final status write failed: {error}"));
        }
        self.lock.release();
        self.log("managed control exit");
    }

    fn log(&self, message: &str) {
        let _ = fs::create_dir_all(&self.config.paths.out);
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.config.paths.log)
        {
            let _ = writeln!(file, "{:x} {message}", unix_nanos());
        }
    }
}

impl GuardHost {
    /// Test/embedding access to the control state without running the loop.
    pub fn state(&self) -> &ControlState {
        &self.state
    }

    pub fn mapping(&mut self) -> &mut MappingLoader {
        &mut self.mapping
    }

    pub fn probe(&self) -> &Arc<dyn HostProbe> {
        &self.probe
    }
}

fn mode_from_str(mode: &str) -> Option<EngineMode> {
    match mode {
        "on" => Some(EngineMode::On),
        "off" => Some(EngineMode::Off),
        "init" => Some(EngineMode::Init),
        "stop" => Some(EngineMode::Stop),
        _ => None,
    }
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn capture_keeps_scoped_paint_and_adds_original_menu_options() {
        let mut observation = json!({
            "scopes": [{"effect": "fx", "parameter": "mode", "en": "First"}],
            "enum_seen": {"Observed": 1},
        });
        let definitions = [CapturedPopupDefinition {
            effect: "fx".into(),
            parameter: "mode".into(),
            options: vec!["First".into(), "Second".into()],
            encoding: "mbcs".into(),
            capacity: 20,
            display_only: false,
        }];
        let mapping = Mapping::from([("First".into(), json!("一"))]);
        merge_capture_definitions(&mut observation, &definitions, &mapping, false);
        assert_eq!(observation["scopes"].as_array().unwrap().len(), 2);
        assert_eq!(observation["scopes"][0]["source"], "paint");
        assert_eq!(observation["scopes"][1]["source"], "definition");
        assert_eq!(observation["scopes"][1]["en"], "Second");
        assert_eq!(
            observation["enum_seen"],
            json!({"Observed": 1, "Second": 1})
        );
        assert_eq!(observation["popup_definitions"][0]["capacity"], 20);
        assert_eq!(observation["popup_definitions"][0]["display_only"], false);
    }

    #[test]
    fn display_only_requires_paint_for_every_option_with_the_same_owner() {
        let painted = json!({
            "scopes": [
                {"effect": "S_Shake", "parameter": "wrap", "en": "No"},
                {"effect": "S_Shake", "parameter": "wrap", "en": "Reflect"},
                {"effect": "another", "parameter": "wrap", "en": "Tile"},
            ],
        });
        let definitions = [CapturedPopupDefinition {
            effect: "S_Shake".into(),
            parameter: "wrap".into(),
            options: vec!["No".into(), "Tile".into(), "Reflect".into()],
            encoding: "utf8".into(),
            capacity: 16,
            display_only: false,
        }];
        let mut incomplete = painted.clone();
        merge_capture_definitions(&mut incomplete, &definitions, &Mapping::new(), true);
        assert_eq!(incomplete["popup_definitions"][0]["display_only"], false);

        let mut painted = painted;
        painted["scopes"][2]["effect"] = json!("S_Shake");
        merge_capture_definitions(&mut painted, &definitions, &Mapping::new(), true);
        assert_eq!(painted["popup_definitions"][0]["display_only"], true);
        assert_eq!(painted["popup_definitions"][0]["capacity"], 16);
    }
}
