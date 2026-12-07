//! Effect-title state machine and authenticated single-owner broker.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{EffectRecord, EffectScope, Target};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleMap {
    /// English registered title -> Chinese translation.
    pub translations: BTreeMap<String, String>,
    /// English registered titles that the hook may recognize.
    pub real_names: BTreeSet<String>,
    /// Effect match name -> registered English title.
    pub title_names: BTreeMap<String, String>,
}

impl TitleMap {
    pub fn from_effects(
        effects: &[EffectRecord],
        translations: &BTreeMap<String, String>,
        scope: &EffectScope,
    ) -> Result<Self, String> {
        let mut map = Self::default();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for effect in effects {
            // The panel compares trimmed captions. The restore journal keeps the exact original.
            let caption = effect.display_name.trim();
            if caption.is_empty() || effect.match_name.is_empty() {
                continue;
            }
            if !scope.allows(&effect.match_name) {
                continue;
            }
            if let Some(previous) = seen.get(&effect.match_name)
                && previous != caption
            {
                return Err(format!(
                    "effect-title:ambiguous-match:{}",
                    effect.match_name
                ));
            }
            seen.insert(effect.match_name.clone(), caption.to_owned());
            map.real_names.insert(caption.to_owned());
            if let Some(value) = translations
                .get(caption)
                .or_else(|| translations.get(&effect.display_name))
                && !value.is_empty()
                && value != caption
                && value != &effect.display_name
            {
                map.translations.insert(caption.to_owned(), value.clone());
            }
        }
        map.title_names = seen;
        Ok(map)
    }

    pub fn is_empty(&self) -> bool {
        self.translations.is_empty() && self.real_names.is_empty()
    }

    pub fn titles_json(&self) -> String {
        serde_json::to_string(&self.translations).expect("serialize title map")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleStats {
    pub running: bool,
    pub paused: bool,
    pub panes: usize,
    pub patched: u64,
    pub pending: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<Value>,
    pub errors: u64,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub pending: bool,
    pub restored: usize,
    pub panes: usize,
}

/// A translated pane recorded by the hook, used to restore after a new
/// session replaces the one that wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleRecord {
    pub pane: String,
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_table: Option<String>,
    pub original: String,
    pub translation: String,
}

pub trait TitleBackend: Send {
    fn start(
        &mut self,
        target: &Target,
        map: &TitleMap,
        scope: Option<&BTreeSet<String>>,
    ) -> Result<(), String>;
    fn set_enabled(&mut self, enabled: bool) -> Result<(), String>;
    fn restore(&mut self) -> Result<RestoreReport, String>;
    fn stats(&mut self) -> Result<TitleStats, String>;
    fn close(&mut self) -> bool;
    /// Restore panes recorded by a previous session. Backends that cannot do
    /// this return `None`; the caller keeps its baseline in that case.
    fn restore_saved(&mut self, _records: &[TitleRecord]) -> Result<Option<RestoreReport>, String> {
        Ok(None)
    }
    fn export_records(&self) -> Result<Vec<TitleRecord>, String> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Off,
    Applied,
    FailedRestored,
    FailedRestoreRequired,
    Closed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Applied => "applied",
            Self::FailedRestored => "failed-restored",
            Self::FailedRestoreRequired => "failed-restore-required",
            Self::Closed => "closed",
        }
    }

    pub fn needs_restore(self) -> bool {
        matches!(self, Self::Applied | Self::FailedRestoreRequired)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TitleError {
    #[error("{0}")]
    Message(String),
}

pub struct EffectOwner {
    backend: Box<dyn TitleBackend>,
    target: Option<Target>,
    map: TitleMap,
    scope: Option<BTreeSet<String>>,
    generation: u64,
    phase: Phase,
    enabled: bool,
    error: String,
    stats: TitleStats,
}

impl EffectOwner {
    pub fn new(backend: Box<dyn TitleBackend>) -> Self {
        Self {
            backend,
            target: None,
            map: TitleMap::default(),
            scope: None,
            generation: 0,
            phase: Phase::Off,
            enabled: false,
            error: String::new(),
            stats: TitleStats::default(),
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    pub fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }

    pub fn stats(&self) -> &TitleStats {
        &self.stats
    }

    pub fn needs_restore(&self) -> bool {
        self.phase.needs_restore() || self.enabled
    }

    pub fn apply(
        &mut self,
        target: &Target,
        generation: u64,
        map: TitleMap,
        scope: EffectScope,
    ) -> Result<TitleStats, String> {
        self.apply_with_saved(target, generation, map, scope, &[])
    }

    pub fn apply_with_saved(
        &mut self,
        target: &Target,
        generation: u64,
        map: TitleMap,
        scope: EffectScope,
        saved: &[TitleRecord],
    ) -> Result<TitleStats, String> {
        if generation < self.generation {
            return Err("effect-title:stale-generation".into());
        }
        if self.phase == Phase::FailedRestoreRequired && generation != self.generation {
            return Err("effect-title:restore-required".into());
        }
        self.generation = generation;
        let scope_names = scope.names().cloned();
        let same_owner =
            self.target.as_ref() == Some(target) && self.map == map && self.scope == scope_names;
        if self.phase == Phase::Applied && same_owner {
            if !self.enabled {
                self.backend.set_enabled(true)?;
                self.enabled = true;
            }
            self.refresh_stats()?;
            return Ok(self.stats.clone());
        }
        let saved = if self.phase == Phase::FailedRestoreRequired {
            // The AE thread can finish a queued restore between polls. Retry
            // only those pending operations before enabling any new captions.
            match self.error.as_str() {
                "effect-title:restore-pending" => {
                    self.restore()?;
                    saved
                }
                "effect-title:restore-saved-pending" if !saved.is_empty() => {
                    self.restore_saved(target, saved)?;
                    &[]
                }
                _ => return Err("effect-title:restore-required".into()),
            }
        } else {
            saved
        };
        if self.phase.needs_restore() {
            self.restore()?;
        }
        if self.phase == Phase::Closed {
            return Err("effect-title:owner-closed".into());
        }
        if map.is_empty() {
            if !saved.is_empty() {
                self.restore_saved(target, saved)?;
            }
            self.phase = Phase::Off;
            self.error.clear();
            self.target = Some(target.clone());
            self.map = map;
            self.scope = scope_names;
            return Ok(self.stats.clone());
        }
        if let Err(error) = self.backend.start(target, &map, scope_names.as_ref()) {
            self.phase = Phase::FailedRestoreRequired;
            self.error = error.clone();
            return Err(error);
        }
        if !saved.is_empty() {
            match self.backend.restore_saved(saved) {
                Ok(Some(report)) if report.pending => {
                    self.phase = Phase::FailedRestoreRequired;
                    self.error = "effect-title:restore-saved-pending".into();
                    return Err(self.error.clone());
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    self.phase = Phase::FailedRestoreRequired;
                    self.error = "effect-title:restore-saved-unsupported".into();
                    return Err(self.error.clone());
                }
                Err(error) => {
                    self.phase = Phase::FailedRestoreRequired;
                    self.error = format!("effect-title:restore-saved:{error}");
                    return Err(self.error.clone());
                }
            }
        }
        self.target = Some(target.clone());
        self.map = map;
        self.scope = scope_names;
        if let Err(error) = self.backend.set_enabled(true) {
            let _ = self.backend.close();
            self.phase = Phase::FailedRestoreRequired;
            self.error = error.clone();
            return Err(error);
        }
        self.enabled = true;
        self.phase = Phase::Applied;
        self.error.clear();
        self.refresh_stats()?;
        Ok(self.stats.clone())
    }

    pub fn restore(&mut self) -> Result<TitleStats, String> {
        if !self.enabled && !self.phase.needs_restore() {
            if self.phase != Phase::Closed {
                self.phase = Phase::Off;
            }
            return Ok(self.stats.clone());
        }
        if let Err(error) = self.backend.set_enabled(false) {
            self.phase = Phase::FailedRestoreRequired;
            self.error = format!("effect-title:disable:{error}");
            return Err(self.error.clone());
        }
        self.enabled = false;
        match self.backend.restore() {
            Ok(report) if report.pending => {
                self.phase = Phase::FailedRestoreRequired;
                self.error = "effect-title:restore-pending".into();
                if let Ok(stats) = self.backend.stats() {
                    self.stats = stats;
                }
                Err(self.error.clone())
            }
            Ok(report) => {
                self.stats.pending = 0;
                self.stats.panes = report.panes;
                self.phase = Phase::Off;
                self.error.clear();
                Ok(self.stats.clone())
            }
            Err(error) => {
                self.phase = Phase::FailedRestoreRequired;
                self.error = format!("effect-title:restore:{error}");
                Err(self.error.clone())
            }
        }
    }

    /// Restore panes written by a previous session before a new title map is
    /// applied. The saved records are validated again by the hook.
    pub fn restore_saved(
        &mut self,
        target: &Target,
        records: &[TitleRecord],
    ) -> Result<TitleStats, String> {
        if records.is_empty() {
            return Ok(self.stats.clone());
        }
        if self.phase == Phase::Applied {
            self.restore()?;
        }
        if let Err(error) = self.backend.start(target, &TitleMap::default(), None) {
            self.phase = Phase::FailedRestoreRequired;
            self.error = format!("effect-title:restore-saved-start:{error}");
            return Err(self.error.clone());
        }
        if let Err(error) = self.backend.set_enabled(false) {
            self.phase = Phase::FailedRestoreRequired;
            self.error = format!("effect-title:restore-saved-disable:{error}");
            return Err(self.error.clone());
        }
        let report = match self.backend.restore_saved(records) {
            Ok(Some(report)) => report,
            Ok(None) => {
                self.phase = Phase::FailedRestoreRequired;
                self.error = "effect-title:restore-saved-unsupported".into();
                return Err(self.error.clone());
            }
            Err(error) => {
                self.phase = Phase::FailedRestoreRequired;
                self.error = format!("effect-title:restore-saved:{error}");
                return Err(self.error.clone());
            }
        };
        if report.pending {
            self.phase = Phase::FailedRestoreRequired;
            self.error = "effect-title:restore-saved-pending".into();
            return Err(self.error.clone());
        }
        self.target = Some(target.clone());
        self.enabled = false;
        self.phase = Phase::Off;
        self.stats.pending = 0;
        self.stats.panes = report.panes;
        self.error.clear();
        Ok(self.stats.clone())
    }

    pub fn export_records(&mut self) -> Result<Vec<TitleRecord>, String> {
        self.backend.export_records()
    }

    pub fn close(&mut self) -> bool {
        if self.phase == Phase::Closed {
            return true;
        }
        if self.needs_restore() && self.restore().is_err() {
            return false;
        }
        let closed = self.backend.close();
        if closed {
            self.phase = Phase::Closed;
            self.enabled = false;
            self.error.clear();
        } else {
            self.phase = Phase::FailedRestoreRequired;
            self.error = "effect-title:close-failed".into();
        }
        closed
    }

    pub fn session_lost(&mut self, host_alive: bool) -> bool {
        if !host_alive {
            self.phase = Phase::Closed;
            self.enabled = false;
            self.error = "effect-title:target-exited".into();
            return self.backend.close();
        }
        self.restore().is_ok()
    }

    pub fn observe(&mut self) -> Value {
        let _ = self.refresh_stats();
        json!({
            "phase": self.phase.as_str(),
            "enabled": self.enabled,
            "target": self.target,
            "scope": self.scope,
            "stats": self.stats,
            "error": self.error,
        })
    }

    fn refresh_stats(&mut self) -> Result<(), String> {
        match self.backend.stats() {
            Ok(stats) => {
                self.stats = stats;
                Ok(())
            }
            Err(error) => {
                self.error = format!("effect-title:stats:{error}");
                Err(self.error.clone())
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("{0}")]
    Message(String),
}

pub struct EffectBroker {
    owner: EffectOwner,
    generation: u64,
    target: Option<Target>,
}

impl EffectBroker {
    pub fn new(owner: EffectOwner) -> Self {
        Self {
            owner,
            generation: 0,
            target: None,
        }
    }

    pub fn ensure(
        &mut self,
        generation: u64,
        target: &Target,
        map: TitleMap,
        scope: EffectScope,
    ) -> Result<Value, String> {
        self.ensure_with_saved(generation, target, map, scope, &[])
    }

    pub fn ensure_with_saved(
        &mut self,
        generation: u64,
        target: &Target,
        map: TitleMap,
        scope: EffectScope,
        saved: &[TitleRecord],
    ) -> Result<Value, String> {
        self.check(generation, target)?;
        let stats = self
            .owner
            .apply_with_saved(target, generation, map, scope, saved)?;
        self.generation = generation;
        self.target = Some(target.clone());
        Ok(json!({"ok": true, "phase": self.owner.phase().as_str(), "stats": stats}))
    }

    pub fn restore_saved(
        &mut self,
        generation: u64,
        target: &Target,
        records: &[TitleRecord],
    ) -> Result<Value, String> {
        self.check(generation, target)?;
        let stats = self.owner.restore_saved(target, records)?;
        self.generation = generation;
        self.target = Some(target.clone());
        Ok(json!({"ok": true, "phase": self.owner.phase().as_str(), "stats": stats}))
    }

    pub fn export_records(&mut self) -> Result<Vec<TitleRecord>, String> {
        self.owner.export_records()
    }

    pub fn needs_restore(&self) -> bool {
        self.owner.needs_restore()
    }

    pub fn phase(&self) -> Phase {
        self.owner.phase()
    }

    pub fn observe(&mut self) -> Value {
        self.owner.observe()
    }

    pub fn close(&mut self) -> bool {
        self.owner.close()
    }

    pub fn pause(&mut self, generation: u64, target: &Target) -> Result<Value, String> {
        self.check(generation, target)?;
        let stats = self.owner.restore()?;
        self.generation = generation;
        Ok(json!({"ok": true, "phase": self.owner.phase().as_str(), "stats": stats}))
    }

    pub fn restore(&mut self, generation: u64, target: &Target) -> Result<Value, String> {
        self.pause(generation, target)
    }

    pub fn stop(&mut self, generation: u64, target: &Target) -> Result<Value, String> {
        self.check(generation, target)?;
        let ok = self.owner.close();
        self.generation = generation;
        Ok(json!({"stopped": ok, "phase": self.owner.phase().as_str()}))
    }

    pub fn ping(&self, target: &Target) -> Result<Value, String> {
        if self.target.as_ref().is_some_and(|owned| owned != target) {
            return Err("effect-broker:host-owner-mismatch".into());
        }
        Ok(json!({
            "running": self.owner.phase() == Phase::Applied,
            "phase": self.owner.phase().as_str(),
            "pid": target.pid,
        }))
    }

    pub fn stats(&mut self, target: &Target) -> Result<Value, String> {
        if self.target.as_ref().is_some_and(|owned| owned != target) {
            return Err("effect-broker:host-owner-mismatch".into());
        }
        Ok(json!({
            "ok": self.owner.phase() == Phase::Applied,
            "phase": self.owner.phase().as_str(),
            "stats": self.owner.observe(),
        }))
    }

    fn check(&mut self, generation: u64, target: &Target) -> Result<(), String> {
        if generation < self.generation {
            return Err("effect-broker:stale-generation".into());
        }
        if self.target.as_ref().is_some_and(|owned| owned != target) {
            let current = self.target.as_ref().expect("checked");
            if self.owner.phase().needs_restore() {
                return Err(format!("effect-broker:host-owner-mismatch:{}", current.pid));
            }
        }
        Ok(())
    }
}
