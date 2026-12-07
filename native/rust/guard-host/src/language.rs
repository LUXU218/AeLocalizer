use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use aelocalizer_effect_owner::{TITLE_AGENT_EXTENSION, request_main_window_redraw};
use aelocalizer_frida_host::HostRpcHandle;
use aelocalizer_frida_language::{
    Agent, AgentFactory, FridaLanguage, LanguageConfig as FridaConfig, LanguageTarget, Mapping,
};
use aelocalizer_guard_core::{HostIdentity, mapping::Mapping as GuardMapping};
use aelocalizer_guard_profile::render_agent;
use aelocalizer_popup_session::{
    POPUP_AGENT_EXTENSION, PopupRpc, PopupRpcSlot, SharedPopupRpc, rpc_slot,
};
use serde_json::Value;

use crate::{
    adaptation::AutoAdapter,
    host::{HostConfig, LanguageOutcome, LanguagePort},
};

const DEPLOYED_AGENT_RELATIVE: &str = "guard_runtime/rust/language/agent.js";

/// Bridges the Frida transport to the guard control loop.
///
/// An explicit `--language-agent`/`AELOC_LANGUAGE_AGENT` remains an override
/// for diagnostics. Otherwise the agent is derived from the attached AE image
/// with the production profile pipeline. A deployed `agent.js` is used only
/// when the target has no sibling `AfterFXLib.dll` (packaged non-AE tests), so
/// a real AE target never silently falls back to a stale generated agent.
pub struct FridaGuardLanguage {
    inner: FridaLanguage,
    popup_slot: PopupRpcSlot,
    popup_rpc: Option<HostRpcHandle>,
    adapter: Arc<Mutex<AutoAdapter>>,
    profile_probe: bool,
    redrawn_presentation: Option<(u64, bool, u64)>,
}

struct GuardPopupRpc(HostRpcHandle);

impl PopupRpc for GuardPopupRpc {
    fn call(&self, method: &str, args: &[Value], timeout: Duration) -> Result<Value, String> {
        // This redraw probe is optional, and its budget includes time queued behind other RPCs.
        let result = if method == "aelocTitlePresentation" {
            self.0
                .observe_before(method, args, Instant::now() + timeout)
        } else {
            self.0.rpc(method, args, timeout)
        };
        result.map_err(|error| error.to_string())
    }
}

impl FridaGuardLanguage {
    pub fn production(config: &HostConfig) -> Self {
        Self::production_with_slot(config, rpc_slot())
    }

    /// Production language session that also publishes its RPC-only handle so
    /// the popup writer can share the one verified loaded script.
    pub fn production_with_slot(config: &HostConfig, popup_slot: PopupRpcSlot) -> Self {
        let settings = FridaConfig::default();
        let explicit = config.language_agent.clone().or_else(|| {
            std::env::var_os("AELOC_LANGUAGE_AGENT")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        });
        let deployed = config.paths.data_root.join(DEPLOYED_AGENT_RELATIVE);
        let title_enabled = config.title_enabled;
        let adapter = Arc::new(Mutex::new(AutoAdapter::new(config.paths.data_root.clone())));
        let inner = if let Some(path) = explicit {
            FridaLanguage::with_agent_path(Some(path), settings)
        } else {
            FridaLanguage::with_agent_factory(
                production_factory(
                    deployed.is_file().then_some(deployed),
                    title_enabled,
                    Arc::clone(&adapter),
                ),
                settings,
            )
        };
        Self {
            inner,
            popup_slot,
            popup_rpc: None,
            adapter,
            profile_probe: false,
            redrawn_presentation: None,
        }
    }

    pub fn phase(&self) -> aelocalizer_frida_language::SessionPhase {
        self.inner.phase()
    }

    fn refresh_window(&mut self) {
        let (Some(target), Some(state)) = (self.inner.target(), self.inner.presentation_state())
        else {
            return;
        };
        if self.redrawn_presentation != Some(state) && request_main_window_redraw(target.pid) {
            self.redrawn_presentation = Some(state);
        }
    }

    fn sync_popup_rpc(&mut self) {
        let handle = self.inner.rpc_handle();
        if self
            .popup_rpc
            .as_ref()
            .zip(handle.as_ref())
            .is_some_and(|(previous, current)| previous.same_host(current))
        {
            return;
        }
        if let Ok(mut slot) = self.popup_slot.lock() {
            // The title port uses the shared handle to identify the loaded
            // script. Replacing it during a refresh drops the live owner and
            // needlessly restores and relocalizes its captions.
            *slot = handle
                .clone()
                .map(|handle| Arc::new(GuardPopupRpc(handle)) as SharedPopupRpc);
            self.popup_rpc = handle;
        }
    }
}

fn production_factory(
    deployed: Option<PathBuf>,
    title_enabled: bool,
    adapter: Arc<Mutex<AutoAdapter>>,
) -> AgentFactory {
    Arc::new(move |target: &LanguageTarget, mapping: &Mapping| {
        let image = PathBuf::from(&target.image);
        let folder = image
            .parent()
            .ok_or_else(|| "language-target-image-has-no-directory".to_owned())?;
        let afterfxlib = folder.join("AfterFXLib.dll");
        let dvaui = folder.join("dvaui.dll");
        if !afterfxlib.is_file() {
            if let Some(path) = &deployed {
                return aelocalizer_frida_language::Agent::load(path)
                    .map_err(|error| format!("deployed-language-agent: {error}"));
            }
            return Err(format!(
                "production-profile-afterfxlib-missing:{}",
                afterfxlib.display()
            ));
        }
        let profiles = adapter
            .lock()
            .map_err(|_| "adapter-state-unavailable".to_owned())?
            .production(target, &afterfxlib, &dvaui)
            .map_err(|error| format!("production-profile: {error}"))?;
        let mapping: serde_json::Map<String, Value> = mapping
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut source = render_agent(&profiles, &mapping)
            .map_err(|error| format!("production-agent-render: {error}"))?;
        source.push('\n');
        source.push_str(POPUP_AGENT_EXTENSION);
        if title_enabled {
            source.push('\n');
            source.push_str(TITLE_AGENT_EXTENSION);
        }
        Ok(Agent::from_source("aeloc-production", source))
    })
}

impl LanguagePort for FridaGuardLanguage {
    fn set_profile_probe(&mut self, on: bool) {
        self.profile_probe = on;
    }

    fn apply(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &GuardMapping,
    ) -> LanguageOutcome {
        if let Ok(mut adapter) = self.adapter.lock() {
            adapter.set_mode(self.profile_probe || mode == "on");
        }
        let mapping: Mapping = mapping
            .iter()
            .filter(|(key, _)| key.as_str() != aelocalizer_guard_core::mapping::TITLE_KEY)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let outcome = self.inner.apply(
            mode == "on",
            &LanguageTarget::new(host.pid, host.ctime, host.image.clone()),
            generation,
            &mapping,
        );
        self.sync_popup_rpc();
        if outcome.ready {
            self.refresh_window();
        }
        LanguageOutcome {
            ready: outcome.ready,
            error: outcome.error,
        }
    }

    fn refresh(&mut self, mode: &str, generation: u64, mapping: &GuardMapping) -> LanguageOutcome {
        if let Ok(mut adapter) = self.adapter.lock() {
            adapter.set_mode(self.profile_probe || mode == "on");
        }
        let mapping: Mapping = mapping
            .iter()
            .filter(|(key, _)| key.as_str() != aelocalizer_guard_core::mapping::TITLE_KEY)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let outcome = self.inner.refresh(mode == "on", generation, &mapping);
        self.sync_popup_rpc();
        if outcome.ready {
            self.refresh_window();
        }
        LanguageOutcome {
            ready: outcome.ready,
            error: outcome.error,
        }
    }

    fn diagnostics(&mut self) -> Value {
        let mut diagnostics = self.inner.diagnostics();
        if let Ok(adapter) = self.adapter.lock() {
            diagnostics["draw"]["adaptation"] = adapter.diagnostics();
        }
        diagnostics
    }

    fn lost(&self) -> bool {
        matches!(
            self.inner.phase(),
            aelocalizer_frida_language::SessionPhase::Failed
        )
    }

    fn observe(&mut self) -> Value {
        self.inner.observe()
    }

    fn popup_streams(&self) -> Vec<u64> {
        self.inner.popup_streams()
    }

    fn typed_popup_supported(&self) -> bool {
        self.adapter
            .lock()
            .map_or(true, |adapter| adapter.popup_verified())
    }

    fn close(&mut self) -> bool {
        if let Ok(mut adapter) = self.adapter.lock() {
            adapter.cancel();
        }
        let released = self.inner.close().released;
        self.sync_popup_rpc();
        released
    }
}
