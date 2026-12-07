use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use aelocalizer_frida_host::{
    Host, HostConfig, HostError, HostEvent, HostRpcHandle, HostStartupTiming, ScriptMessage,
};
use serde_json::{Map, Value, json};

use crate::agent::{Agent, AgentError};

pub type Mapping = BTreeMap<String, Value>;

/// Builds the agent for a specific target. The production guard uses this to
/// derive profiles from the attached AE image instead of shipping a
/// pre-generated agent file. The factory is invoked once per target image and
/// again only when the target image changes.
pub type AgentFactory =
    Arc<dyn Fn(&LanguageTarget, &Mapping) -> Result<Agent, String> + Send + Sync>;

const DEFAULT_AGENT_RELATIVE: &str = "guard_runtime/rust/language/agent.js";
const MAX_VISIBLE_STREAMS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Idle,
    Starting,
    Ready,
    Degraded,
    Failed,
    Closed,
}

impl SessionPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageTarget {
    pub pid: u32,
    pub ctime: u64,
    pub image: String,
}

impl LanguageTarget {
    pub fn new(pid: u32, ctime: u64, image: impl Into<String>) -> Self {
        Self {
            pid,
            ctime,
            image: image.into(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LanguageConfig {
    pub command_timeout: Duration,
    pub ready_timeout: Duration,
    pub rpc_timeout: Duration,
    pub close_timeout: Duration,
    pub drain_timeout: Duration,
}

impl Default for LanguageConfig {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(15),
            ready_timeout: Duration::from_secs(15),
            rpc_timeout: Duration::from_secs(5),
            close_timeout: Duration::from_secs(5),
            drain_timeout: Duration::from_secs(2),
        }
    }
}

impl LanguageConfig {
    fn host_config(self) -> HostConfig {
        HostConfig {
            command_timeout: self.command_timeout,
            shutdown_timeout: self.close_timeout,
            ..HostConfig::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionOutcome {
    pub ready: bool,
    pub error: String,
}

impl SessionOutcome {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseReport {
    /// The script/session handles were released.
    pub released: bool,
    /// `mode(false)`/drain could not prove every native write was restored.
    pub restore_unknown: bool,
}

pub struct FridaLanguage {
    agent_path: Option<PathBuf>,
    agent_factory: Option<AgentFactory>,
    agent_target: Option<String>,
    agent: Option<Agent>,
    agent_error: String,
    config: LanguageConfig,
    host: Option<Host>,
    target: Option<LanguageTarget>,
    phase: SessionPhase,
    ready: bool,
    frida_version: String,
    agent_profile_ms: Option<u64>,
    frida_startup: Option<HostStartupTiming>,
    frida_open_ms: Option<u64>,
    frida_attach_ms: Option<u64>,
    agent_init_ms: Option<u64>,
    close_steps: Value,
    enabled: Option<bool>,
    wire: u64,
    applied_gen: u64,
    mapping: Option<Mapping>,
    stats: Value,
    observed: Value,
    error: String,
    map_error: String,
    session_lost: bool,
    target_lost: bool,
    messages: u64,
    messages_dropped: u64,
    error_count: u64,
    sessions: u64,
    visible_streams: BTreeSet<u64>,
    restore_unknown: bool,
}

impl FridaLanguage {
    /// Resolve `AELOC_LANGUAGE_AGENT`, falling back to the deployed agent
    /// path under the data root. The file is read on first apply so a guard
    /// started before deployment does not cache a stale miss.
    pub fn from_environment(data_root: impl AsRef<Path>, config: LanguageConfig) -> Self {
        let explicit = std::env::var_os("AELOC_LANGUAGE_AGENT").filter(|value| !value.is_empty());
        let default = data_root.as_ref().join(DEFAULT_AGENT_RELATIVE);
        let agent_path = explicit.map(PathBuf::from).or(Some(default));
        Self::with_agent_path(agent_path, config)
    }

    pub fn with_agent_path(agent_path: Option<PathBuf>, config: LanguageConfig) -> Self {
        Self {
            agent_path,
            agent_factory: None,
            agent_target: None,
            agent: None,
            agent_error: "rust-language-agent-missing".to_owned(),
            config,
            host: None,
            target: None,
            phase: SessionPhase::Idle,
            ready: false,
            frida_version: String::new(),
            agent_profile_ms: None,
            frida_startup: None,
            frida_open_ms: None,
            frida_attach_ms: None,
            agent_init_ms: None,
            close_steps: Value::Null,
            enabled: None,
            wire: 0,
            applied_gen: 0,
            mapping: None,
            stats: json!({}),
            observed: Value::Null,
            error: String::new(),
            map_error: String::new(),
            session_lost: false,
            target_lost: false,
            messages: 0,
            messages_dropped: 0,
            error_count: 0,
            sessions: 0,
            visible_streams: BTreeSet::new(),
            restore_unknown: false,
        }
    }

    pub fn with_agent(agent: Agent, config: LanguageConfig) -> Self {
        let mut language = Self::with_agent_path(None, config);
        language.agent = Some(agent);
        language.agent_error.clear();
        language
    }

    pub fn with_agent_factory(factory: AgentFactory, config: LanguageConfig) -> Self {
        let mut language = Self::with_agent_path(None, config);
        language.agent_factory = Some(factory);
        language
    }

    pub fn phase(&self) -> SessionPhase {
        self.phase
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Attach/load/ready/setmap/mode. Reuses an existing verified session for
    /// the same PID and creation time; a different target is closed first.
    pub fn apply(
        &mut self,
        enabled: bool,
        target: &LanguageTarget,
        generation: u64,
        mapping: &Mapping,
    ) -> SessionOutcome {
        if generation < self.applied_gen {
            return SessionOutcome::unavailable("stale-generation");
        }
        self.agent_profile_ms = None;
        self.frida_startup = None;
        self.frida_open_ms = None;
        self.frida_attach_ms = None;
        self.agent_init_ms = None;
        if !self.ensure_agent(target, mapping) {
            self.phase = SessionPhase::Failed;
            self.ready = false;
            return SessionOutcome::unavailable(self.agent_error.clone());
        }

        if self.host.is_some() {
            self.drain_events();
            if self.session_lost || self.target_lost {
                self.discard_dead();
                return SessionOutcome::unavailable(self.failure_text("language-session-lost"));
            }
            let same_target = self.target.as_ref() == Some(target);
            if same_target && matches!(self.phase, SessionPhase::Ready | SessionPhase::Degraded) {
                return self.sync_existing(enabled, generation, mapping);
            }
            if !self.close().released {
                return SessionOutcome::unavailable("previous-language-session-close-failed");
            }
        }

        self.start(enabled, target, generation, mapping)
    }

    /// Periodic health and dictionary refresh. A stats/mode/map failure makes
    /// the session not ready but keeps the attached host for retry. A target
    /// detach, script destruction, or actor failure releases it.
    pub fn refresh(&mut self, enabled: bool, generation: u64, mapping: &Mapping) -> SessionOutcome {
        if generation < self.applied_gen {
            return SessionOutcome::unavailable("stale-generation");
        }
        if self.host.is_none() {
            return SessionOutcome::unavailable(
                self.failure_text("language-session-not-connected"),
            );
        }
        self.drain_events();
        if self.session_lost || self.target_lost {
            self.discard_dead();
            return SessionOutcome::unavailable(self.failure_text("language-session-lost"));
        }
        self.sync_existing(enabled, generation, mapping)
    }

    fn sync_existing(
        &mut self,
        enabled: bool,
        generation: u64,
        mapping: &Mapping,
    ) -> SessionOutcome {
        if self.enabled != Some(enabled) {
            let wire = self.next_wire();
            if let Err(error) = self.rpc_bool_mode(enabled, wire) {
                self.degrade(format!("language-mode:{error}"));
                return SessionOutcome::unavailable(self.error.clone());
            }
            self.enabled = Some(enabled);
        }
        if self.mapping.as_ref() != Some(mapping) {
            if let Err(error) = self.rpc_set_map(mapping) {
                self.map_error = short(&error.to_string());
                self.degrade(format!("language-map:{error}"));
                return SessionOutcome::unavailable(self.error.clone());
            }
            self.mapping = Some(mapping.clone());
            self.map_error.clear();
        }
        if let Err(error) = self.refresh_stats() {
            self.degrade(format!("language-stats:{error}"));
            return SessionOutcome::unavailable(self.error.clone());
        }
        self.applied_gen = generation;
        self.phase = SessionPhase::Ready;
        self.ready = true;
        self.error.clear();
        SessionOutcome::ready()
    }

    pub fn diagnostics(&self) -> Value {
        let mut draw = match &self.stats {
            Value::Object(object) => object.clone(),
            _ => Map::new(),
        };
        draw.insert("agent".to_owned(), json!(self.agent_name()));
        draw.insert("phase".to_owned(), json!(self.phase.as_str()));
        draw.insert("messages".to_owned(), json!(self.messages));
        draw.insert("messages_dropped".to_owned(), json!(self.messages_dropped));
        draw.insert("error_count".to_owned(), json!(self.error_count));
        draw.insert("sessions".to_owned(), json!(self.sessions));
        draw.insert("agent_profile_ms".to_owned(), json!(self.agent_profile_ms));
        draw.insert(
            "frida_startup".to_owned(),
            json!(self.frida_startup.map(|timing| json!({
                "runtime_init_us": timing.runtime_init.as_micros(),
                "device_manager_us": timing.device_manager.as_micros(),
                "local_device_us": timing.local_device.as_micros(),
            }))),
        );
        draw.insert("frida_open_ms".to_owned(), json!(self.frida_open_ms));
        draw.insert("frida_attach_ms".to_owned(), json!(self.frida_attach_ms));
        draw.insert("agent_init_ms".to_owned(), json!(self.agent_init_ms));
        if !self.close_steps.is_null() {
            draw.insert("close_steps".to_owned(), self.close_steps.clone());
        }
        draw.insert(
            "visible_streams".to_owned(),
            json!(self.visible_streams.len()),
        );
        if !self.frida_version.is_empty() {
            draw.insert("frida_version".to_owned(), json!(self.frida_version));
        }
        let target = self
            .target
            .as_ref()
            .map(|target| {
                json!({
                    "pid": target.pid,
                    "ctime": target.ctime,
                    "image": target.image,
                })
            })
            .unwrap_or(Value::Null);
        json!({
            "draw": Value::Object(draw),
            "draw_error": self.error,
            "map_error": self.map_error,
            "popup": {},
            "popup_error": "",
            "popup_restore_unknown": self.restore_unknown,
            "identity": {
                "source": "rust-frida",
                "agent": self.agent_name(),
                "frida_version": self.frida_version,
                "target": target,
            },
            "rows_pending": false,
            "background_discovery_pending": false,
            "stop_stage": "",
            "stop_reason": "",
            "stop_detail": "",
        })
    }

    pub fn observe(&mut self) -> Value {
        if !self.ready {
            return Value::Null;
        }
        let Some(host) = self.host.as_ref() else {
            return Value::Null;
        };
        let (Some(agent), Some(target)) = (self.agent.as_ref(), self.target.as_ref()) else {
            return Value::Null;
        };
        match host.rpc(&agent.rpc.observe, &[], self.config.rpc_timeout) {
            Ok(Value::Object(mut fields)) => {
                fields.insert(
                    "host".to_owned(),
                    json!({"pid": target.pid, "ctime": target.ctime, "image": target.image}),
                );
                let value = Value::Object(fields);
                self.observed = value.clone();
                value
            }
            Ok(_) => {
                self.error = "language-observe:not-an-object".to_owned();
                Value::Null
            }
            Err(error) => {
                self.error = format!("language-observe:{}", short(&error.to_string()));
                self.error_count = self.error_count.saturating_add(1);
                Value::Null
            }
        }
    }

    /// OFF, drain, unload, detach. Returns `released=false` while the session
    /// is intentionally kept attached because a native write could not be
    /// proven drained; the next close retries, matching the Python agent.
    pub fn close(&mut self) -> CloseReport {
        if self.host.is_none() {
            self.target = None;
            self.ready = false;
            self.visible_streams.clear();
            self.phase = SessionPhase::Closed;
            return CloseReport {
                released: true,
                restore_unknown: self.restore_unknown,
            };
        }
        let mut steps = Map::new();
        let start = Instant::now();
        self.drain_events();
        steps.insert("events_us".to_owned(), json!(start.elapsed().as_micros()));
        if self.session_lost || self.target_lost {
            let start = Instant::now();
            self.discard_dead();
            steps.insert("discard_us".to_owned(), json!(start.elapsed().as_micros()));
            self.close_steps = Value::Object(steps);
            return CloseReport {
                released: true,
                restore_unknown: false,
            };
        }

        let mut restore_unknown = false;
        if self.enabled == Some(true) {
            let wire = self.next_wire();
            let start = Instant::now();
            let result = self.rpc_bool_mode(false, wire);
            steps.insert("mode_off_us".to_owned(), json!(start.elapsed().as_micros()));
            match result {
                Ok(true) => self.enabled = Some(false),
                Ok(false) => {
                    restore_unknown = true;
                    self.error = "language-close-mode-rejected".to_owned();
                }
                Err(error) => {
                    restore_unknown = true;
                    self.error = format!("language-close-mode:{}", short(&error.to_string()));
                }
            }
        }
        if !restore_unknown {
            let start = Instant::now();
            let idle = self.drain_until_idle();
            steps.insert("drain_us".to_owned(), json!(start.elapsed().as_micros()));
            if !idle {
                self.close_steps = Value::Object(steps);
                self.error = "language-close-drain-timeout".to_owned();
                self.restore_unknown = true;
                return CloseReport {
                    released: false,
                    restore_unknown: true,
                };
            }
        }

        let host = self.host.take().expect("checked above");
        let start = Instant::now();
        let unload = host.unload_script();
        steps.insert("unload_us".to_owned(), json!(start.elapsed().as_micros()));
        let start = Instant::now();
        let shutdown = host.shutdown();
        steps.insert("shutdown_us".to_owned(), json!(start.elapsed().as_micros()));
        self.close_steps = Value::Object(steps);
        let released = shutdown.is_ok();
        self.target = None;
        self.enabled = None;
        self.ready = false;
        self.visible_streams.clear();
        self.phase = SessionPhase::Closed;
        if self.agent_factory.is_some() {
            // Re-derive on the next attach so an AE restart/update cannot
            // reuse profiles or hooks generated for the old binary.
            self.agent = None;
            self.agent_target = None;
        }
        if let Err(error) = unload {
            restore_unknown = true;
            self.error = format!("language-close-unload:{}", short(&error.to_string()));
        }
        if let Err(error) = shutdown {
            self.error = format!("language-close-shutdown:{}", short(&error.to_string()));
        }
        self.restore_unknown |= restore_unknown;
        CloseReport {
            released,
            restore_unknown: self.restore_unknown,
        }
    }

    pub fn target(&self) -> Option<&LanguageTarget> {
        self.target.as_ref()
    }

    /// A changed session, mode or successfully applied map needs a fresh paint.
    pub fn presentation_state(&self) -> Option<(u64, bool, u64)> {
        let sequence = self.stats.get("map_seq").and_then(Value::as_u64)?;
        Some((self.sessions, self.enabled?, sequence))
    }

    /// RPC-only view of the verified session's loaded script.
    ///
    /// Auxiliary owners (popup definitions, effect titles) share the one
    /// production agent instead of opening a second host session. The handle
    /// stops accepting calls as soon as this session shuts down.
    pub fn rpc_handle(&self) -> Option<HostRpcHandle> {
        self.host.as_ref().map(Host::rpc_handle)
    }

    pub fn observed(&self) -> &Value {
        &self.observed
    }

    /// Current visible activity stream addresses reported by the agent.
    ///
    /// These are read-only hints for popup discovery. The set is replaced by
    /// each agent snapshot and cleared when the target/session changes.
    pub fn popup_streams(&self) -> Vec<u64> {
        self.visible_streams.iter().copied().collect()
    }

    fn start(
        &mut self,
        enabled: bool,
        target: &LanguageTarget,
        generation: u64,
        mapping: &Mapping,
    ) -> SessionOutcome {
        self.phase = SessionPhase::Starting;
        self.ready = false;
        self.visible_streams.clear();
        self.error.clear();
        self.map_error.clear();
        self.session_lost = false;
        self.target_lost = false;
        self.restore_unknown = false;
        self.stats = json!({});
        self.observed = Value::Null;
        let Some(agent) = self.agent.clone() else {
            self.phase = SessionPhase::Failed;
            return SessionOutcome::unavailable(self.agent_error.clone());
        };

        let open_started = Instant::now();
        let host = match Host::spawn(self.config.host_config()) {
            Ok(host) => host,
            Err(error) => return self.fail_start("language-open", error),
        };
        let ready = match host.wait_ready(self.config.ready_timeout) {
            Ok(ready) => ready,
            Err(error) => return self.fail_start_host(host, "language-ready", error),
        };
        self.frida_open_ms = Some(elapsed_ms(open_started));
        self.frida_startup = ready.startup;
        self.frida_version = ready.frida_version;
        let attach_started = Instant::now();
        if let Err(error) = host.attach(target.pid) {
            return self.fail_start_host(host, "language-attach", error);
        }
        self.frida_attach_ms = Some(elapsed_ms(attach_started));
        let init_started = Instant::now();
        if let Err(error) = host.load_script(agent.source.clone(), agent.name.clone()) {
            return self.fail_start_host(host, "language-load", error);
        }
        self.drain_from(&host);
        if self.session_lost || self.target_lost {
            let detail = self.failure_text("language-load-detached");
            return self.fail_start_host(host, "language-load", detail);
        }

        let ready_value = match host.rpc(&agent.rpc.ready, &[], self.config.ready_timeout) {
            Ok(value) => value,
            Err(error) => return self.fail_start_host(host, "language-agent-ready", error),
        };
        if !truthy(&ready_value) {
            return self.fail_start_host(host, "language-agent-ready", "agent rejected ready");
        }
        self.agent_init_ms = Some(elapsed_ms(init_started));
        if let Err(error) = self.rpc_set_map_on(&host, mapping) {
            self.map_error = short(&error.to_string());
            return self.fail_start_host(host, "language-map", error);
        }
        let wire = self.next_wire();
        match self.mode_on(&host, enabled, wire) {
            Ok(true) => {}
            Ok(false) => {
                return self.fail_start_host(host, "language-mode", "agent rejected mode");
            }
            Err(error) => return self.fail_start_host(host, "language-mode", error),
        }
        let stats = match host.rpc(&agent.rpc.stats, &[], self.config.rpc_timeout) {
            Ok(stats) => normalize_stats(stats),
            Err(error) => return self.fail_start_host(host, "language-stats", error),
        };

        self.host = Some(host);
        self.target = Some(target.clone());
        self.enabled = Some(enabled);
        self.mapping = Some(mapping.clone());
        self.stats = stats;
        self.sessions = self.sessions.saturating_add(1);
        self.applied_gen = generation;
        self.phase = SessionPhase::Ready;
        self.ready = true;
        self.error.clear();
        self.map_error.clear();
        SessionOutcome::ready()
    }

    fn fail_start(&mut self, stage: &str, error: impl std::fmt::Display) -> SessionOutcome {
        let message = format!("{stage}:{}", short(&error.to_string()));
        self.clear_session_state();
        self.phase = SessionPhase::Failed;
        self.error = message.clone();
        SessionOutcome::unavailable(message)
    }

    fn fail_start_host(
        &mut self,
        host: Host,
        stage: &str,
        error: impl std::fmt::Display,
    ) -> SessionOutcome {
        let _ = host.unload_script();
        let _ = host.shutdown();
        let message = format!("{stage}:{}", short(&error.to_string()));
        self.clear_session_state();
        self.phase = SessionPhase::Failed;
        self.error = message.clone();
        self.restore_unknown = true;
        SessionOutcome::unavailable(message)
    }

    fn clear_session_state(&mut self) {
        self.host = None;
        self.target = None;
        self.ready = false;
        self.enabled = None;
        self.visible_streams.clear();
        self.mapping = None;
        self.stats = json!({});
        self.observed = Value::Null;
        self.session_lost = false;
        self.target_lost = false;
    }

    fn discard_dead(&mut self) {
        let error = self.failure_text("language-session-lost");
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
        self.clear_session_state();
        self.phase = SessionPhase::Failed;
        self.error = error;
        if self.agent_factory.is_some() {
            // A restarted AE may be a different build at the same image path.
            self.agent = None;
            self.agent_target = None;
        }
    }

    fn ensure_agent(&mut self, target: &LanguageTarget, mapping: &Mapping) -> bool {
        if let Some(factory) = &self.agent_factory {
            if self.agent.is_some() && self.agent_target.as_deref() == Some(&target.image) {
                return true;
            }
            let started = Instant::now();
            let agent = factory(target, mapping);
            self.agent_profile_ms = Some(elapsed_ms(started));
            match agent {
                Ok(agent) => {
                    self.agent = Some(agent);
                    self.agent_target = Some(target.image.clone());
                    self.agent_error.clear();
                    true
                }
                Err(error) => {
                    self.agent = None;
                    self.agent_target = None;
                    self.agent_error = error;
                    false
                }
            }
        } else {
            if self.agent.is_some() {
                return true;
            }
            let Some(path) = self.agent_path.as_ref() else {
                return false;
            };
            match Agent::load(path) {
                Ok(agent) => {
                    self.agent = Some(agent);
                    self.agent_error.clear();
                    true
                }
                Err(error) => {
                    self.agent_error = agent_error_text(path, error);
                    false
                }
            }
        }
    }

    fn agent_name(&self) -> String {
        self.agent
            .as_ref()
            .map(|agent| agent.name.clone())
            .unwrap_or_default()
    }

    fn next_wire(&mut self) -> u64 {
        self.wire = self.wire.saturating_add(1);
        self.wire
    }

    fn rpc_bool_mode(&self, enabled: bool, wire: u64) -> Result<bool, HostError> {
        let host = self.host.as_ref().ok_or(HostError::ActorStopped)?;
        self.mode_on(host, enabled, wire)
    }

    fn mode_on(&self, host: &Host, enabled: bool, wire: u64) -> Result<bool, HostError> {
        let agent = self.agent.as_ref().ok_or(HostError::ActorStopped)?;
        let value = host.rpc(
            &agent.rpc.mode,
            &[Value::Bool(enabled), json!(wire)],
            self.config.rpc_timeout,
        )?;
        Ok(truthy(&value))
    }

    fn rpc_set_map(&self, mapping: &Mapping) -> Result<(), HostError> {
        let host = self.host.as_ref().ok_or(HostError::ActorStopped)?;
        self.rpc_set_map_on(host, mapping)
    }

    fn rpc_set_map_on(&self, host: &Host, mapping: &Mapping) -> Result<(), HostError> {
        let agent = self.agent.as_ref().ok_or(HostError::ActorStopped)?;
        let value = host.rpc(
            &agent.rpc.set_map,
            &[Value::Object(mapping.clone().into_iter().collect())],
            self.config.rpc_timeout,
        )?;
        if truthy(&value) {
            Ok(())
        } else {
            Err(HostError::InvalidState("agent rejected map".to_owned()))
        }
    }

    fn refresh_stats(&mut self) -> Result<(), HostError> {
        let host = self.host.as_ref().ok_or(HostError::ActorStopped)?;
        let agent = self.agent.as_ref().ok_or(HostError::ActorStopped)?;
        let stats = host.rpc(&agent.rpc.stats, &[], self.config.rpc_timeout)?;
        self.stats = normalize_stats(stats);
        Ok(())
    }

    fn drain_until_idle(&mut self) -> bool {
        let deadline = Instant::now() + self.config.drain_timeout;
        loop {
            self.drain_events();
            if self.session_lost || self.target_lost {
                return true;
            }
            match self.refresh_stats() {
                Ok(()) => {}
                Err(error) => {
                    self.error = format!("language-drain-stats:{}", short(&error.to_string()));
                    return false;
                }
            }
            let pending = self.stats.get("pending").map(stat_zero);
            let active = self.stats.get("active").map(stat_zero);
            match (pending, active) {
                (Some(true), Some(true)) => return true,
                (Some(_), Some(_)) => {}
                _ => {
                    self.error = "language-drain-stats-incomplete".to_owned();
                    return false;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn drain_events(&mut self) {
        let mut events = Vec::new();
        let mut lost = false;
        if let Some(host) = self.host.as_ref() {
            loop {
                match host.try_event() {
                    Ok(Some(event)) => events.push(event),
                    Ok(None) => break,
                    Err(_) => {
                        lost = true;
                        break;
                    }
                }
            }
        }
        for event in events {
            self.accept_event(event);
        }
        if lost {
            self.session_lost = true;
            self.ready = false;
            self.error = "language-actor-stopped".to_owned();
        }
    }

    fn drain_from(&mut self, host: &Host) {
        loop {
            match host.try_event() {
                Ok(Some(event)) => self.accept_event(event),
                Ok(None) => break,
                Err(_) => {
                    self.session_lost = true;
                    break;
                }
            }
        }
    }

    fn accept_event(&mut self, event: HostEvent) {
        match event {
            HostEvent::Message(message) => {
                self.messages = self.messages.saturating_add(1);
                // Critical events overtake queued messages from the old script.
                if !self.session_lost && !self.target_lost {
                    self.ingest_message(message);
                }
            }
            HostEvent::MessagesDropped { count } => {
                self.messages_dropped = self.messages_dropped.saturating_add(count);
                if self.error.is_empty() {
                    self.error = format!("language-messages-dropped:{count}");
                }
            }
            HostEvent::SessionDetached { expected, .. } => {
                if !expected {
                    self.target_lost = true;
                    self.ready = false;
                    self.visible_streams.clear();
                    self.phase = SessionPhase::Failed;
                    self.error = "language-target-detached".to_owned();
                }
            }
            HostEvent::ScriptDestroyed => {
                self.session_lost = true;
                self.ready = false;
                self.visible_streams.clear();
                self.phase = SessionPhase::Failed;
                self.error = "language-script-destroyed".to_owned();
            }
            HostEvent::Fatal { error } => {
                self.session_lost = true;
                self.ready = false;
                self.visible_streams.clear();
                self.phase = SessionPhase::Failed;
                self.error = format!("language-actor-failed:{}", short(&error));
            }
            HostEvent::Stopped => {
                self.session_lost = true;
                self.ready = false;
                self.visible_streams.clear();
                self.phase = SessionPhase::Failed;
                self.error = "language-actor-stopped".to_owned();
            }
            HostEvent::Ready { .. } | HostEvent::Attached { .. } | HostEvent::ScriptLoaded => {}
        }
    }

    fn ingest_message(&mut self, message: ScriptMessage) {
        let Ok(value) = serde_json::from_str::<Value>(&message.json) else {
            return;
        };
        if value.get("type").and_then(Value::as_str) == Some("error") {
            let detail = value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("agent script error");
            self.error = format!("language-script:{}", short(detail));
            self.error_count = self.error_count.saturating_add(1);
            return;
        }
        let Some(payload) = value.get("payload").and_then(Value::as_object) else {
            return;
        };
        if let Some(error) = payload.get("error").and_then(Value::as_str) {
            self.error = format!("language-agent:{}", short(error));
            self.error_count = self.error_count.saturating_add(1);
        }
        if let Some(streams) = payload.get("popup_streams").and_then(Value::as_array) {
            let mut visible = BTreeSet::new();
            for item in streams.iter().take(MAX_VISIBLE_STREAMS) {
                let address = item
                    .as_str()
                    .and_then(|text| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok())
                    .or_else(|| item.as_u64());
                if let Some(address) = address.filter(|address| {
                    *address > 0 && *address < 0x8000_0000_0000 && *address % 8 == 0
                }) {
                    visible.insert(address);
                }
            }
            self.visible_streams = visible;
        }
    }

    fn degrade(&mut self, detail: impl Into<String>) {
        self.ready = false;
        self.phase = SessionPhase::Degraded;
        self.error = detail.into();
    }

    fn failure_text(&self, fallback: &str) -> String {
        if self.error.is_empty() {
            fallback.to_owned()
        } else {
            self.error.clone()
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl Drop for FridaLanguage {
    fn drop(&mut self) {
        if self.host.is_some() {
            let _ = self.close();
        }
    }
}

fn agent_error_text(path: &Path, error: AgentError) -> String {
    match error {
        AgentError::Io { .. } => format!("rust-language-agent-missing:{}", path.display()),
        other => format!("rust-language-agent-invalid:{}", short(&other.to_string())),
    }
}

fn normalize_stats(value: Value) -> Value {
    if value.is_object() { value } else { json!({}) }
}

fn stat_zero(value: &Value) -> bool {
    match value {
        Value::Bool(value) => !*value,
        Value::Number(number) => number.as_u64() == Some(0),
        Value::Null => true,
        _ => false,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

fn short(value: &str) -> String {
    value.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn language() -> FridaLanguage {
        FridaLanguage::with_agent_path(None, LanguageConfig::default())
    }

    fn message(value: Value) -> ScriptMessage {
        ScriptMessage {
            json: value.to_string(),
            data: None,
        }
    }

    fn streams(values: &[Value]) -> ScriptMessage {
        message(json!({"payload": {"popup_streams": values}}))
    }

    #[test]
    fn popup_stream_messages_replace_the_snapshot_and_filter_invalid_addresses() {
        let mut language = language();
        language.ingest_message(streams(&[
            json!("0x1000"),
            json!("0x1008"),
            json!(4096),
            json!("0x1001"),
            json!("0x0"),
            json!("0x800000000000"),
            json!("not-an-address"),
        ]));
        assert_eq!(language.popup_streams(), vec![0x1000, 0x1008]);

        language.ingest_message(streams(&[json!("0x2000")]));
        assert_eq!(
            language.popup_streams(),
            vec![0x2000],
            "each agent snapshot must replace stale stream addresses"
        );

        language.ingest_message(streams(&[]));
        assert!(language.popup_streams().is_empty());
    }

    #[test]
    fn popup_streams_are_bounded() {
        let mut language = language();
        let values: Vec<Value> = (0..200)
            .map(|index| json!(format!("0x{:x}", 0x1000 + index * 8)))
            .collect();
        language.ingest_message(streams(&values));
        let streams = language.popup_streams();
        assert_eq!(streams.len(), MAX_VISIBLE_STREAMS);
        assert_eq!(streams.last().copied(), Some(0x1000 + 127 * 8));
    }

    #[test]
    fn popup_streams_clear_on_disconnect_close_and_state_reset() {
        let mut language = language();
        language.ingest_message(streams(&[json!("0x1000")]));
        language.accept_event(HostEvent::Stopped);
        assert!(language.popup_streams().is_empty());

        language.ingest_message(streams(&[json!("0x2000")]));
        language.clear_session_state();
        assert!(language.popup_streams().is_empty());

        language.ingest_message(streams(&[json!("0x3000")]));
        assert!(language.close().released);
        assert!(language.popup_streams().is_empty());
        assert!(language.target().is_none());
    }

    #[test]
    fn destroyed_script_keeps_its_error_when_stale_messages_arrive() {
        let mut language = language();
        language.ingest_message(streams(&[json!("0x1000")]));
        language.accept_event(HostEvent::ScriptDestroyed);
        language.accept_event(HostEvent::Message(streams(&[json!("0x2000")])));
        language.accept_event(HostEvent::Message(message(json!({
            "type": "error",
            "description": "queued script error",
        }))));
        assert_eq!(language.phase(), SessionPhase::Failed);
        assert!(!language.is_ready());
        assert!(language.popup_streams().is_empty());
        assert_eq!(
            language.diagnostics()["draw_error"],
            "language-script-destroyed",
        );
    }
}
