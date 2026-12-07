//! Opt-in Rust effect-title owner for the production guard.
//!
//! Every read and write goes through the one verified Frida script that also
//! carries the language and popup extensions; this port never opens AE for
//! writing. Panes translated by a previous guard session are persisted as a
//! `TitleRecord` baseline before the agent writes them, so the next session
//! can restore the original captions after an unexpected exit.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use aelocalizer_effect_owner::{
    AgentTitleBackend, EffectBroker, EffectOwner, EffectRecord, EffectScope, Phase, Target,
    TitleMap, TitleRecord, TitleRpc, read_effects,
};
use aelocalizer_guard_core::{
    HostIdentity,
    identity::process_identity,
    mapping::{Mapping, TITLE_KEY},
};
use aelocalizer_guard_profile::{effect_title_owner_profile, known_version, pe::sha256_file};
use aelocalizer_popup_scan::{Process, Profile, load_adopted_profile};
use aelocalizer_popup_session::{PopupRpcSlot, SharedPopupRpc};
use serde_json::{Value, json};

use crate::{
    host::{HostConfig, TitleOutcome, TitlePort},
    io::{MAX_CONTROL_BYTES, atomic_write, read_json, remove_if_exists},
};

const BASELINE_RELATIVE: &str = "guard_runtime/title_baseline.json";

struct GuardTitleRpc(SharedPopupRpc);

impl TitleRpc for GuardTitleRpc {
    fn call(&self, method: &str, args: &[Value], timeout: Duration) -> Result<Value, String> {
        self.0
            .call(method, args, timeout)
            .map_err(|error| error.to_string())
    }
}

struct TitleCatalog {
    effects: Vec<EffectRecord>,
    profile: Value,
    flt_sha: String,
    tdb_sha: String,
    version: String,
}

struct TitleBaseline {
    path: PathBuf,
    target: String,
    records: Vec<TitleRecord>,
    error: String,
}

impl TitleBaseline {
    fn load(path: PathBuf) -> Self {
        let mut baseline = Self {
            path,
            target: String::new(),
            records: Vec::new(),
            error: String::new(),
        };
        match read_json(&baseline.path) {
            Ok(Some(value)) => {
                let target = value
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let records = value.get("records").cloned().map_or_else(
                    || Err("records-missing".to_owned()),
                    |records| {
                        serde_json::from_value::<Vec<TitleRecord>>(records)
                            .map_err(|error| error.to_string())
                    },
                );
                match records {
                    Ok(records) if !target.is_empty() => {
                        baseline.target = target;
                        baseline.records = records;
                    }
                    Ok(_) => baseline.error = "baseline-target-missing".into(),
                    Err(error) => baseline.error = format!("baseline-records:{error}"),
                }
            }
            Ok(None) => {}
            Err(error) => baseline.error = format!("baseline-read:{error}"),
        }
        baseline
    }

    fn switch_target(&mut self, target: &str) {
        if self.target == target {
            return;
        }
        self.target = target.to_owned();
        self.records.clear();
        self.error.clear();
        remove_if_exists(&self.path);
    }

    fn owner_has_exited(&self) -> Result<bool, String> {
        if self.records.is_empty() {
            return Ok(true);
        }
        let pid = self
            .target
            .split('|')
            .next()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|pid| *pid != 0)
            .ok_or("title-baseline-invalid-target")?;
        match process_identity(pid) {
            Ok(Some(owner)) => Ok(NativeTitlePort::target_key(&owner) != self.target),
            Ok(None) => Err("title-baseline-previous-target-unverified".into()),
            Err(_) => Ok(true),
        }
    }

    fn store(&mut self, records: &[TitleRecord]) -> Result<(), String> {
        if records.is_empty() {
            self.clear();
            return Ok(());
        }
        if records == self.records && self.error.is_empty() && self.path.is_file() {
            return Ok(());
        }
        let document = json!({
            "schema": "aeloc-rust-title-baseline/1",
            "target": self.target,
            "records": records,
        });
        let bytes = serde_json::to_vec(&document).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_CONTROL_BYTES {
            self.error = "baseline-write:too-large".into();
            return Err(self.error.clone());
        }
        if let Err(error) = atomic_write(&self.path, &bytes) {
            self.error = format!("baseline-write:{error}");
            return Err(self.error.clone());
        }
        self.records = records.to_vec();
        self.error.clear();
        Ok(())
    }

    fn clear(&mut self) {
        self.records.clear();
        self.error.clear();
        remove_if_exists(&self.path);
    }
}

pub struct NativeTitlePort {
    data_root: PathBuf,
    rpc_slot: PopupRpcSlot,
    broker: Option<EffectBroker>,
    catalog: Option<TitleCatalog>,
    title_map: Option<TitleMap>,
    current_mapping: Mapping,
    target: Option<Target>,
    rpc_handle: Option<SharedPopupRpc>,
    baseline: TitleBaseline,
    last: TitleOutcome,
    restore_unknown: bool,
    timings_us: BTreeMap<&'static str, u128>,
}

impl NativeTitlePort {
    pub fn with_rpc(config: &HostConfig, rpc_slot: PopupRpcSlot) -> Self {
        Self {
            data_root: config.paths.data_root.clone(),
            rpc_slot,
            broker: None,
            catalog: None,
            title_map: None,
            current_mapping: Mapping::new(),
            target: None,
            rpc_handle: None,
            baseline: TitleBaseline::load(config.paths.data_root.join(BASELINE_RELATIVE)),
            last: TitleOutcome::disabled(),
            restore_unknown: false,
            timings_us: BTreeMap::new(),
        }
    }

    fn target(host: &HostIdentity) -> Target {
        Target::new(host.pid, host.ctime, host.image.clone())
    }

    fn target_key(host: &HostIdentity) -> String {
        format!(
            "{}|{}|{}",
            host.pid,
            host.ctime,
            host.image.to_ascii_lowercase()
        )
    }

    fn translations(mapping: &Mapping) -> BTreeMap<String, String> {
        if let Some(titles) = mapping
            .get(TITLE_KEY)
            .and_then(|value| value["translations"].as_object())
        {
            return titles
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
        }
        mapping
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(|text| (key.clone(), text.to_owned()))
            })
            .collect()
    }

    fn scope(mapping: &Mapping) -> EffectScope {
        match mapping
            .get(TITLE_KEY)
            .and_then(|value| value["scope"].as_array())
        {
            Some(names) => {
                EffectScope::only(names.iter().filter_map(Value::as_str).map(str::to_owned))
            }
            None => EffectScope::all(),
        }
    }

    fn build_catalog(&mut self, host: &HostIdentity) -> Result<TitleCatalog, String> {
        let started = Instant::now();
        let process = Process::attach_ae(host.pid)
            .map_err(|error| format!("title-catalog-attach:{error}"))?;
        if process.creation_time() != host.ctime
            || !process
                .image()
                .to_string_lossy()
                .eq_ignore_ascii_case(&host.image)
        {
            return Err("title-catalog-target-changed".into());
        }
        let modules = process
            .modules()
            .map_err(|error| format!("title-catalog-modules:{error}"))?;
        let module = |name: &str| {
            modules
                .iter()
                .find(|module| module.name.eq_ignore_ascii_case(name))
                .cloned()
                .ok_or_else(|| format!("title-catalog-module-missing:{name}"))
        };
        let flt = module("flt.dll")?;
        let tdb = module("tdb.dll")?;
        let afterfxlib = module("afterfxlib.dll")?;
        let flt_sha =
            sha256_file(&flt.path).map_err(|error| format!("title-catalog-flt-digest:{error}"))?;
        let tdb_sha =
            sha256_file(&tdb.path).map_err(|error| format!("title-catalog-tdb-digest:{error}"))?;
        let legacy = (!known_version("flt", &flt_sha).is_empty())
            .then(|| Profile::load(&self.data_root, &flt_sha));
        let profile = if let Some(Ok(profile)) = legacy {
            profile
        } else {
            let draw_sha = sha256_file(&afterfxlib.path)
                .map_err(|error| format!("title-catalog-draw-digest:{error}"))?;
            load_adopted_profile(&self.data_root, &flt_sha, &tdb_sha, &draw_sha)
                .map_err(|error| format!("title-catalog-profile:{error}"))?
                .map(|adopted| adopted.layout)
                .ok_or_else(|| {
                    legacy.and_then(Result::err).map_or_else(
                        || "title-catalog-adopted-profile-missing".to_owned(),
                        |error| format!("title-catalog-profile:{error}"),
                    )
                })?
        };
        if !profile.tdb_sha.eq_ignore_ascii_case(&tdb_sha) {
            return Err(format!("title-catalog-tdb-mismatch:{}", profile.tdb_sha));
        }
        let title_profile = effect_title_owner_profile(&afterfxlib.path, Some(&tdb.path))
            .map_err(|error| format!("title-catalog-owner-profile:{error}"))?;
        self.timings_us
            .insert("profile_us", started.elapsed().as_micros());
        let started = Instant::now();
        let effects = read_effects(&process, &profile, flt.base)
            .map_err(|error| format!("title-catalog-effects:{error}"))?;
        self.timings_us
            .insert("effect_registry_us", started.elapsed().as_micros());
        Ok(TitleCatalog {
            effects,
            profile: title_profile,
            flt_sha,
            tdb_sha,
            version: profile.version,
        })
    }

    fn ensure_ready(&mut self, host: &HostIdentity, mapping: &Mapping) -> Result<(), String> {
        let target = Self::target(host);
        let shared = self
            .rpc_slot
            .lock()
            .map_err(|_| "title-rpc-slot-poisoned".to_owned())?
            .clone()
            .ok_or_else(|| "title-rpc-not-attached".to_owned())?;
        let rpc_changed = self
            .rpc_handle
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &shared));
        let target_changed = self.target.as_ref() != Some(&target);
        if rpc_changed || target_changed {
            let key = Self::target_key(host);
            if self.baseline.target.is_empty() && !self.baseline.error.is_empty() {
                return Err(self.baseline.error.clone());
            }
            if self.baseline.target != key && !self.baseline.owner_has_exited()? {
                return Err("title-baseline-previous-target-still-alive".into());
            }
            self.broker = None;
            self.catalog = None;
            self.title_map = None;
            self.target = Some(target.clone());
            self.rpc_handle = Some(shared);
            self.baseline.switch_target(&key);
            self.restore_unknown = !self.baseline.records.is_empty();
        }
        if self.catalog.is_none() {
            self.catalog = Some(self.build_catalog(host)?);
        }
        if self.title_map.is_none() || &self.current_mapping != mapping {
            let started = Instant::now();
            let catalog = self.catalog.as_ref().expect("built above");
            self.title_map = Some(
                TitleMap::from_effects(
                    &catalog.effects,
                    &Self::translations(mapping),
                    &Self::scope(mapping),
                )
                .map_err(|error| format!("title-map:{error}"))?,
            );
            self.current_mapping = mapping.clone();
            self.timings_us
                .insert("effect_owner_match_us", started.elapsed().as_micros());
        }
        if self.broker.is_none() {
            let profile = self.catalog.as_ref().expect("built above").profile.clone();
            let rpc: Arc<dyn TitleRpc> = Arc::new(GuardTitleRpc(
                self.rpc_handle.clone().ok_or("title-rpc-not-attached")?,
            ));
            self.broker = Some(EffectBroker::new(EffectOwner::new(Box::new(
                AgentTitleBackend::new(rpc, profile),
            ))));
        }
        Ok(())
    }

    fn sync_journal(&mut self) -> Result<(), String> {
        let rpc = self.rpc_handle.as_ref().ok_or("title-rpc-not-attached")?;
        let timeout = Duration::from_secs(5);
        let journal = rpc.call("aelocTitleJournal", &[], timeout)?;
        if journal["ok"] != true {
            return Err("title-journal:invalid-response".into());
        }
        let records: Vec<TitleRecord> = serde_json::from_value(journal["records"].clone())
            .map_err(|error| format!("title-journal:{error}"))?;
        self.baseline.store(&records)?;
        if journal["pending"] == true {
            let response = rpc.call("aelocTitleApprove", &[json!(records)], timeout)?;
            if response["ok"] != true {
                return Err("title-journal:approval-failed".into());
            }
        }
        Ok(())
    }

    fn field_outcome(&mut self, mode: &str, error: Option<String>) -> TitleOutcome {
        let observe = self
            .broker
            .as_mut()
            .map(EffectBroker::observe)
            .unwrap_or_else(|| json!({"phase": "idle", "enabled": false}));
        let phase = observe
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("idle")
            .to_owned();
        let owner_error = observe
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let error = error
            .filter(|value| !value.is_empty())
            .or_else(|| (!owner_error.is_empty()).then_some(owner_error))
            .unwrap_or_default();
        let restore_unknown = self.restore_unknown
            || phase == "failed-restore-required"
            || (!self.baseline.records.is_empty() && self.broker.is_none());
        let ready = match mode {
            "on" => {
                phase == "applied"
                    || (phase == "off" && self.title_map.as_ref().is_some_and(TitleMap::is_empty))
            }
            "off" => matches!(phase.as_str(), "off" | "closed"),
            _ => true,
        } && error.is_empty()
            && !restore_unknown;
        let mut diag = json!({
            "backend": "rust-frida-title",
            "source": "production-agent-extension",
            "phase": phase,
            "enabled": observe.get("enabled").cloned().unwrap_or(json!(false)),
            "owner": observe,
            "baseline_records": self.baseline.records.len(),
            "baseline_path": self.baseline.path.display().to_string(),
            "baseline_error": self.baseline.error,
            "restore_unknown": restore_unknown,
            "timings_us": self.timings_us,
        });
        if let Some(catalog) = self.catalog.as_ref()
            && let Some(object) = diag.as_object_mut()
        {
            object.insert("ae_version".to_owned(), json!(catalog.version));
            object.insert("flt_sha".to_owned(), json!(catalog.flt_sha));
            object.insert("tdb_sha".to_owned(), json!(catalog.tdb_sha));
        }
        TitleOutcome {
            ready,
            error,
            phase,
            restore_unknown,
            diag,
        }
    }

    fn advance(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> TitleOutcome {
        self.timings_us.clear();
        if mode != "on" && mode != "off" {
            return self.field_outcome(mode, None);
        }
        if let Err(error) = self.ensure_ready(host, mapping) {
            return self.field_outcome(mode, Some(error));
        }
        let target = self.target.clone().expect("ensured above");
        let broker = self.broker.as_mut().expect("ensured above");
        if mode == "on" {
            let map = self.title_map.clone().expect("ensured above");
            let saved = if self.restore_unknown {
                self.baseline.records.as_slice()
            } else {
                &[]
            };
            let started = Instant::now();
            let result =
                broker.ensure_with_saved(generation, &target, map, Self::scope(mapping), saved);
            self.timings_us
                .insert("effect_broker_us", started.elapsed().as_micros());
            if let Err(error) = result {
                return self.field_outcome(mode, Some(error));
            }
            self.restore_unknown = false;
            let error = if broker.phase() == Phase::Applied {
                self.sync_journal().err()
            } else {
                self.baseline.clear();
                None
            };
            return self.field_outcome(mode, error);
        }
        let started = Instant::now();
        let result = if self.restore_unknown && !self.baseline.records.is_empty() {
            broker.restore_saved(generation, &target, &self.baseline.records)
        } else {
            broker.pause(generation, &target)
        };
        self.timings_us
            .insert("restore_us", started.elapsed().as_micros());
        if let Err(error) = result {
            return self.field_outcome(mode, Some(error));
        }
        self.baseline.clear();
        self.restore_unknown = false;
        self.field_outcome(mode, None)
    }
}

impl TitlePort for NativeTitlePort {
    fn apply(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> TitleOutcome {
        self.last = self.advance(mode, host, generation, mapping);
        self.last.clone()
    }

    fn refresh(
        &mut self,
        mode: &str,
        host: &HostIdentity,
        generation: u64,
        mapping: &Mapping,
    ) -> TitleOutcome {
        self.apply(mode, host, generation, mapping)
    }

    fn status(&self, _mode: &str) -> TitleOutcome {
        self.last.clone()
    }

    fn close(&mut self) -> bool {
        if (self.restore_unknown || self.broker.is_none())
            && self.baseline.owner_has_exited() != Ok(true)
        {
            self.restore_unknown = true;
            self.last = self.field_outcome("off", Some("title-baseline-awaiting-recovery".into()));
            return false;
        }
        let Some(mut broker) = self.broker.take() else {
            self.baseline.clear();
            self.restore_unknown = false;
            self.last = TitleOutcome::disabled();
            return true;
        };
        if broker.close() {
            self.baseline.clear();
            self.restore_unknown = false;
            self.last = TitleOutcome::disabled();
            true
        } else {
            self.broker = Some(broker);
            self.last = self.field_outcome("off", None);
            false
        }
    }

    fn session_lost(&mut self, host_alive: bool) -> bool {
        let pending = self
            .broker
            .as_ref()
            .is_some_and(EffectBroker::needs_restore)
            || !self.baseline.records.is_empty();
        self.broker = None;
        self.catalog = None;
        self.title_map = None;
        self.target = None;
        self.rpc_handle = None;
        if host_alive {
            self.restore_unknown = pending;
            self.last = TitleOutcome {
                ready: false,
                error: "title-session-lost".into(),
                phase: "session-lost".into(),
                restore_unknown: pending,
                diag: json!({
                    "backend": "rust-frida-title",
                    "phase": "session-lost",
                    "baseline_records": self.baseline.records.len(),
                    "restore_unknown": pending,
                }),
            };
        } else if self.baseline.owner_has_exited() == Ok(true) {
            self.baseline.clear();
            self.restore_unknown = false;
            self.last = TitleOutcome::disabled();
        } else {
            self.restore_unknown = true;
            self.last = self.field_outcome("off", Some("title-baseline-awaiting-recovery".into()));
        }
        true
    }

    fn needs_restore(&self) -> bool {
        self.broker
            .as_ref()
            .is_some_and(EffectBroker::needs_restore)
            || !self.baseline.records.is_empty()
    }

    fn diagnostics(&self) -> Value {
        json!({
            "backend": "rust-frida-title",
            "phase": self.last.phase,
            "error": self.last.error,
            "restore_unknown": self.last.restore_unknown,
            "baseline_records": self.baseline.records.len(),
            "baseline_path": self.baseline.path,
            "baseline_error": self.baseline.error,
            "diag": self.last.diag,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn record() -> TitleRecord {
        TitleRecord {
            pane: "0x1000".into(),
            topic: "0x2000".into(),
            topic_table: Some("0x3000".into()),
            original: "Burst".into(),
            translation: "爆裂".into(),
        }
    }

    #[test]
    fn baseline_roundtrips_and_is_discarded_for_a_new_target() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("guard_runtime/title_baseline.json");
        let mut baseline = TitleBaseline::load(path.clone());
        baseline.switch_target("10|20|afterfx.exe");
        baseline.store(&[record()]).unwrap();
        assert!(path.exists());

        let loaded = TitleBaseline::load(path.clone());
        assert_eq!(loaded.target, "10|20|afterfx.exe");
        assert_eq!(loaded.records, vec![record()]);
        assert!(loaded.error.is_empty());

        let mut loaded = loaded;
        loaded.switch_target("11|21|afterfx.exe");
        assert!(loaded.records.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn empty_store_removes_the_baseline_and_malformed_input_reports_an_error() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("title_baseline.json");
        let mut baseline = TitleBaseline::load(path.clone());
        baseline.switch_target("10|20|afterfx.exe");
        baseline.store(&[record()]).unwrap();
        baseline.store(&[]).unwrap();
        assert!(!path.exists());

        std::fs::write(&path, b"{ broken").unwrap();
        let loaded = TitleBaseline::load(path.clone());
        assert!(loaded.records.is_empty());
        assert!(loaded.error.contains("baseline-read"));
    }

    #[test]
    fn title_baseline_does_not_accept_records_it_failed_to_persist() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("title_baseline.json");
        std::fs::create_dir(&path).unwrap();
        let mut baseline = TitleBaseline::load(path);
        baseline.switch_target("10|20|afterfx.exe");
        let _ = baseline.store(&[record()]);
        assert!(baseline.records.is_empty());
        assert!(baseline.error.contains("baseline-write"));
    }

    #[test]
    fn another_session_loss_preserves_a_live_baseline_owner() {
        let folder = tempdir().unwrap();
        let config = HostConfig::new(folder.path(), None);
        let mut title = NativeTitlePort::with_rpc(&config, aelocalizer_popup_session::rpc_slot());
        let own = process_identity(std::process::id()).unwrap().unwrap();
        title
            .baseline
            .switch_target(&NativeTitlePort::target_key(&own));
        title.baseline.store(&[record()]).unwrap();

        assert!(title.session_lost(false));
        assert_eq!(title.baseline.records, vec![record()]);
        assert!(!title.close());
        assert!(title.baseline.path.is_file());
    }
}
