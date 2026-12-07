//! Control protocol v1 state machine, ported from `ControlState`.
//!
//! Rejected requests never commit generation, mode or readiness. A new host
//! may replace an old one only after the old identity is proven dead.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::identity::{HostIdentity, HostProbe, HostStatus, ProductionProbe};

pub const PROTOCOL: &str = "aeloc-managed-guard/1";
pub const CONTROL_VERSION: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineMode {
    On,
    Off,
    Init,
    Stop,
}

impl EngineMode {
    pub fn parse(value: Option<&Value>) -> Option<Self> {
        match value?.as_str()? {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            "init" => Some(Self::Init),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Init => "init",
            Self::Stop => "stop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestOutcome {
    pub accepted: bool,
    pub error: Option<&'static str>,
    pub stop_requested: bool,
}

impl RequestOutcome {
    fn reject(error: &'static str) -> Self {
        Self {
            accepted: false,
            error: Some(error),
            stop_requested: false,
        }
    }

    fn accept(stop_requested: bool) -> Self {
        Self {
            accepted: true,
            error: None,
            stop_requested,
        }
    }
}

pub struct ControlState {
    probe: Arc<dyn HostProbe>,
    pub host: Option<HostIdentity>,
    pub session: String,
    pub last_gen: u64,
    pub mode: String,
    pub language_requested: bool,
    pub title_requested: bool,
    pub state: String,
    pub error: String,
    pub session_lost: bool,
    pub request_id: String,
    pub language_ready: bool,
    pub phase: String,
    pub applied_gen: u64,
    pub pending: bool,
    pub rows_pending: bool,
    pub background_discovery_pending: bool,
    pub idempotent: bool,
    pub popup_skipped: u64,
    pub popup_reasons: Value,
    pub popup_unsupported: u64,
    pub popup_error: String,
    pub popup_restore_unknown: bool,
    pub title_enabled: bool,
    pub title_ready: bool,
    pub title_error: String,
    pub title_phase: String,
    pub title_restore_unknown: bool,
    pub title_diag: Value,
    pub identity: Value,
    pub popup_diag: Value,
    pub discovery_diag: Value,
    pub draw_stats: Value,
    pub draw_error: String,
    pub map_error: String,
    pub stop_stage: String,
    pub stop_reason: String,
    pub stop_detail: String,
    pub effect_restore_pending: bool,
}

impl Default for ControlState {
    fn default() -> Self {
        Self::new(Arc::new(ProductionProbe))
    }
}

impl ControlState {
    pub fn new(probe: Arc<dyn HostProbe>) -> Self {
        Self {
            probe,
            host: None,
            session: String::new(),
            last_gen: 0,
            mode: "off".to_owned(),
            language_requested: false,
            title_requested: false,
            state: "ready".to_owned(),
            error: String::new(),
            session_lost: false,
            request_id: String::new(),
            language_ready: false,
            phase: "control".to_owned(),
            applied_gen: 0,
            pending: false,
            rows_pending: false,
            background_discovery_pending: false,
            idempotent: false,
            popup_skipped: 0,
            popup_reasons: json!({}),
            popup_unsupported: 0,
            popup_error: String::new(),
            popup_restore_unknown: false,
            title_enabled: false,
            title_ready: true,
            title_error: String::new(),
            title_phase: "off".to_owned(),
            title_restore_unknown: false,
            title_diag: json!({}),
            identity: json!({}),
            popup_diag: json!({}),
            discovery_diag: json!({}),
            draw_stats: json!({}),
            draw_error: String::new(),
            map_error: String::new(),
            stop_stage: String::new(),
            stop_reason: String::new(),
            stop_detail: String::new(),
            effect_restore_pending: false,
        }
    }

    pub fn with_production_probe() -> Self {
        Self::default()
    }

    /// Replace the probe in tests or embedding; production code keeps the
    /// Win32 tri-state probe.
    pub fn set_probe(&mut self, probe: Arc<dyn HostProbe>) {
        self.probe = probe;
    }

    pub fn host_key(host: &HostIdentity) -> String {
        format!("{}|{}|{}", host.pid, host.ctime, host.image)
    }

    fn host_status(&self) -> HostStatus {
        self.host
            .as_ref()
            .map_or(HostStatus::Dead, |host| self.probe.status(host))
    }

    pub fn language_mode(&self) -> &str {
        self.channel_mode(self.language_requested)
    }

    pub fn title_mode(&self) -> &str {
        self.channel_mode(self.title_requested)
    }

    fn channel_mode(&self, requested: bool) -> &str {
        if self.mode == "on" && !requested {
            "off"
        } else {
            &self.mode
        }
    }

    pub fn status(&self, runtime_pid: u32, runtime_ctime: u64, ready: bool) -> Value {
        let mut status = Map::new();
        status.insert("protocol".to_owned(), json!(PROTOCOL));
        status.insert("control_version".to_owned(), json!(CONTROL_VERSION));
        status.insert("control_ready".to_owned(), json!(ready));
        status.insert("language_ready".to_owned(), json!(self.language_ready));
        status.insert("phase".to_owned(), json!(self.phase));
        status.insert("ready".to_owned(), json!(ready));
        status.insert("runtime_pid".to_owned(), json!(runtime_pid));
        status.insert("runtime_ctime".to_owned(), json!(runtime_ctime));
        status.insert(
            "host".to_owned(),
            self.host
                .as_ref()
                .and_then(|host| serde_json::to_value(host).ok())
                .unwrap_or(Value::Null),
        );
        status.insert("session".to_owned(), json!(self.session));
        status.insert("gen".to_owned(), json!(self.last_gen));
        status.insert("ack_gen".to_owned(), json!(self.last_gen));
        status.insert("applied_gen".to_owned(), json!(self.applied_gen));
        status.insert("mode".to_owned(), json!(self.mode));
        status.insert(
            "channels".to_owned(),
            json!({"language": self.language_requested, "title": self.title_requested}),
        );
        status.insert("state".to_owned(), json!(self.state));
        status.insert("pending".to_owned(), json!(self.pending));
        status.insert("error".to_owned(), json!(self.error));
        status.insert("rows_pending".to_owned(), json!(self.rows_pending));
        status.insert(
            "background_discovery_pending".to_owned(),
            json!(self.background_discovery_pending),
        );
        status.insert("popup_skipped".to_owned(), json!(self.popup_skipped));
        status.insert("popup_reasons".to_owned(), self.popup_reasons.clone());
        status.insert(
            "popup_unsupported".to_owned(),
            json!(self.popup_unsupported),
        );
        status.insert("popup_error".to_owned(), json!(self.popup_error));
        status.insert(
            "popup_restore_unknown".to_owned(),
            json!(self.popup_restore_unknown),
        );
        status.insert("title_enabled".to_owned(), json!(self.title_enabled));
        status.insert("title_ready".to_owned(), json!(self.title_ready));
        status.insert("title_error".to_owned(), json!(self.title_error));
        status.insert("title_phase".to_owned(), json!(self.title_phase));
        status.insert(
            "title_restore_unknown".to_owned(),
            json!(self.title_restore_unknown),
        );
        status.insert("title_diag".to_owned(), self.title_diag.clone());
        status.insert("draw_stats".to_owned(), self.draw_stats.clone());
        status.insert("draw_error".to_owned(), json!(self.draw_error));
        status.insert("identity".to_owned(), self.identity.clone());
        status.insert("popup_diag".to_owned(), self.popup_diag.clone());
        status.insert("discovery_diag".to_owned(), self.discovery_diag.clone());
        status.insert("map_error".to_owned(), json!(self.map_error));
        status.insert("stop_stage".to_owned(), json!(self.stop_stage));
        status.insert("stop_reason".to_owned(), json!(self.stop_reason));
        status.insert("stop_detail".to_owned(), json!(self.stop_detail));
        status.insert(
            "effect_restore_pending".to_owned(),
            json!(self.effect_restore_pending),
        );
        status.insert("session_lost".to_owned(), json!(self.session_lost));
        status.insert("request_id".to_owned(), json!(self.request_id));
        status.insert("updated".to_owned(), json!(unix_time()));
        Value::Object(status)
    }

    pub fn mark_session_lost(&mut self) {
        if self.host.is_some() && self.host_status() == HostStatus::Dead {
            self.session_lost = true;
            self.mode = "off".to_owned();
            self.language_requested = false;
            self.title_requested = false;
            self.state = "session-lost".to_owned();
            self.error = "host-exited".to_owned();
            self.language_ready = false;
            self.phase = "control".to_owned();
            self.pending = false;
            self.rows_pending = false;
            self.background_discovery_pending = false;
            self.discovery_diag = json!({});
        }
    }

    pub fn handle(&mut self, request: &Value) -> RequestOutcome {
        self.idempotent = false;
        let Some(object) = request.as_object() else {
            return RequestOutcome::reject("request");
        };
        if object.get("protocol").and_then(Value::as_str) != Some(PROTOCOL) {
            return RequestOutcome::reject("protocol");
        }
        let Some(mode) = EngineMode::parse(object.get("mode")) else {
            return RequestOutcome::reject("mode");
        };

        if mode == EngineMode::Stop {
            self.language_requested = false;
            self.title_requested = false;
            self.mode = "stop".to_owned();
            self.state = "stopped".to_owned();
            self.error.clear();
            self.request_id = request_id(object.get("request_id"));
            self.language_ready = false;
            self.pending = false;
            self.phase = "control".to_owned();
            self.rows_pending = false;
            self.background_discovery_pending = false;
            self.discovery_diag = json!({});
            return RequestOutcome::accept(true);
        }

        let (language_requested, title_requested) = match object.get("channels") {
            None => (mode == EngineMode::On, mode == EngineMode::On),
            Some(channels) => {
                let (Some(language), Some(title)) =
                    (channels["language"].as_bool(), channels["title"].as_bool())
                else {
                    return RequestOutcome::reject("channels");
                };
                if (language || title) != (mode == EngineMode::On) {
                    return RequestOutcome::reject("channels-mode");
                }
                (language, title)
            }
        };

        let Some(generation) = object
            .get("gen")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
        else {
            return RequestOutcome::reject("gen");
        };
        let Some(actual) = self
            .probe
            .validate(object.get("host").unwrap_or(&Value::Null))
        else {
            return RequestOutcome::reject("host");
        };
        let key = Self::host_key(&actual);

        if self.host.is_some() && key != self.session {
            match self.host_status() {
                HostStatus::Alive => return RequestOutcome::reject("host-busy"),
                HostStatus::Unknown => return RequestOutcome::reject("host-unknown"),
                HostStatus::Dead => {
                    self.host = None;
                    self.session.clear();
                    self.session_lost = true;
                    self.mode = "off".to_owned();
                    self.state = "session-lost".to_owned();
                }
            }
        }

        if self.host.is_none() {
            self.host = Some(actual);
            self.session = key;
            self.session_lost = false;
            self.error.clear();
        }

        if generation < self.last_gen {
            return RequestOutcome::reject("stale-gen");
        }
        if generation == self.last_gen {
            if mode.as_str() != self.mode {
                return RequestOutcome::reject("same-gen-mode");
            }
            if (language_requested, title_requested)
                != (self.language_requested, self.title_requested)
            {
                return RequestOutcome::reject("same-gen-channels");
            }
            self.idempotent = true;
            return RequestOutcome::accept(false);
        }

        self.last_gen = generation;
        self.mode = mode.as_str().to_owned();
        self.language_requested = language_requested;
        self.title_requested = title_requested;
        self.state = "control-acked".to_owned();
        self.error.clear();
        self.request_id = request_id(object.get("request_id"));
        self.language_ready = false;
        self.phase = "language-pending".to_owned();
        self.pending = matches!(mode, EngineMode::On | EngineMode::Off);
        self.rows_pending = false;
        self.background_discovery_pending = false;
        self.discovery_diag = json!({});
        RequestOutcome::accept(false)
    }

    /// Copy the language diagnostics shape into status-facing fields.
    pub fn sync_language_diag(&mut self, diagnostics: &Value) {
        let Some(object) = diagnostics.as_object() else {
            self.draw_error = format!("diagnostics:{:.140}", diagnostics);
            return;
        };
        self.draw_stats = object.get("draw").cloned().unwrap_or_else(|| json!({}));
        self.draw_error = string_field(object, "draw_error");
        self.map_error = string_field(object, "map_error");
        self.popup_reasons = object
            .get("popup_reasons")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.popup_unsupported = object
            .get("popup_unsupported")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.popup_error = string_field(object, "popup_error");
        self.popup_restore_unknown = object
            .get("popup_restore_unknown")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.identity = object.get("identity").cloned().unwrap_or_else(|| json!({}));
        self.popup_diag = object.get("popup").cloned().unwrap_or_else(|| json!({}));
        self.rows_pending = object
            .get("rows_pending")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.background_discovery_pending = object
            .get("background_discovery_pending")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.stop_stage = string_field(object, "stop_stage");
        self.stop_reason = string_field(object, "stop_reason");
        self.stop_detail = string_field(object, "stop_detail");
    }
}

fn string_field(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn request_id(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn unix_time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}
