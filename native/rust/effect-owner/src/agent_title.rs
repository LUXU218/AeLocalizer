//! Title backend driven through the guard's one production Frida script.
//!
//! The standalone [`FridaTitleBackend`](crate::FridaTitleBackend) owns its own
//! host and therefore cannot coexist with the language/popup session. This
//! backend shares the production RPC handle and only sends title RPCs; every
//! hook and native SetName still runs inside the verified agent.

use std::{
    collections::BTreeSet,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use crate::{
    Target,
    frida_title::{find_main_window, invalidate_window},
    title::{RestoreReport, TitleBackend, TitleMap, TitleRecord, TitleStats},
};

pub const TITLE_AGENT_EXTENSION: &str = include_str!("title_agent_extension.js");
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const REDRAW_INTERVAL: Duration = Duration::from_millis(120);
const PRESENTATION_POLL: Duration = Duration::from_millis(16);

pub trait TitleRpc: Send + Sync {
    fn call(&self, method: &str, args: &[Value], timeout: Duration) -> Result<Value, String>;
}

pub struct AgentTitleBackend {
    rpc: Arc<dyn TitleRpc>,
    profile: Value,
    target: Option<Target>,
    window: u64,
    installed: bool,
}

impl AgentTitleBackend {
    pub fn new(rpc: Arc<dyn TitleRpc>, profile: Value) -> Self {
        Self {
            rpc,
            profile,
            target: None,
            window: 0,
            installed: false,
        }
    }

    pub fn is_installed(&self) -> bool {
        self.installed
    }

    fn call(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        self.rpc.call(method, args, RPC_TIMEOUT)
    }

    fn object(&self, method: &str, value: Value) -> Result<Map<String, Value>, String> {
        let object = value
            .as_object()
            .cloned()
            .ok_or_else(|| format!("{method}:response"))?;
        if object.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = object
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(format!("{method}:{error}"));
        }
        Ok(object)
    }

    fn redraw_until_presented(&self, attempts: usize, baseline: Option<u64>) {
        if self.window == 0 {
            return;
        }
        redraw_and_observe(
            attempts,
            baseline,
            || invalidate_window(self.window),
            |timeout| {
                self.rpc
                    .call("aelocTitlePresentation", &[], timeout)
                    .ok()
                    .and_then(|value| value.as_u64())
            },
        );
    }

    fn start_args(
        profile: &Value,
        map: &TitleMap,
        scope: Option<&BTreeSet<String>>,
        window: u64,
    ) -> Vec<Value> {
        let mut real = Map::new();
        for name in &map.real_names {
            real.insert(name.clone(), json!(true));
        }
        let scope = scope
            .map(|names| json!(names.iter().cloned().collect::<Vec<_>>()))
            .unwrap_or(Value::Null);
        vec![
            profile.clone(),
            Value::Object(real),
            json!(map.translations),
            json!(map.title_names),
            scope,
            json!(format!("0x{window:X}")),
        ]
    }

    fn drain_restore(&mut self) -> Result<RestoreReport, String> {
        let mut last = RestoreReport::default();
        for _ in 0..20 {
            let value = self.call(
                "aelocTitleRestore",
                &[json!(format!("0x{:X}", self.window))],
            )?;
            let object = self.object("aelocTitleRestore", value)?;
            let pending = object.get("pending").and_then(Value::as_u64).unwrap_or(1);
            last = RestoreReport {
                pending: pending != 0,
                restored: object
                    .get("restored_panes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                panes: object.get("panes").and_then(Value::as_u64).unwrap_or(0) as usize,
            };
            if pending == 0 {
                self.redraw_until_presented(2, object.get("presentation").and_then(Value::as_u64));
                return Ok(last);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(last)
    }
}

fn redraw_and_observe(
    attempts: usize,
    mut baseline: Option<u64>,
    mut invalidate: impl FnMut() -> bool,
    mut observe: impl FnMut(Duration) -> Option<u64>,
) {
    // A modal or a layer without matching titles may produce no new getter result.
    // Keep each redraw attempt in that case.
    for _ in 0..attempts {
        let invalidated = invalidate();
        let deadline = Instant::now() + REDRAW_INTERVAL;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(previous) = baseline.filter(|_| invalidated) else {
                thread::sleep(remaining);
                break;
            };
            thread::sleep(remaining.min(PRESENTATION_POLL));
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match observe(remaining.min(PRESENTATION_POLL)) {
                Some(current) if current > previous => return,
                Some(_) => {}
                None => baseline = None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_completes_after_a_new_getter_result() {
        let mut attempts = 0;
        let mut read = [17, 18].into_iter();
        redraw_and_observe(
            3,
            Some(17),
            || {
                attempts += 1;
                true
            },
            |_| read.next(),
        );
        assert_eq!(attempts, 1);
        assert_eq!(read.next(), None);
    }

    #[test]
    fn redraw_retries_if_presentation_is_unavailable() {
        let mut attempts = 0;
        let mut observations = 0;
        redraw_and_observe(
            3,
            Some(17),
            || {
                attempts += 1;
                attempts > 1
            },
            |_| {
                observations += 1;
                None
            },
        );
        assert_eq!(attempts, 3);
        assert_eq!(observations, 1);
    }
}

impl TitleBackend for AgentTitleBackend {
    fn start(
        &mut self,
        target: &Target,
        map: &TitleMap,
        scope: Option<&BTreeSet<String>>,
    ) -> Result<(), String> {
        target.validate()?;
        if self.installed && self.target.as_ref() != Some(target) {
            let _ = self.call("aelocTitleStop", &[]);
            self.installed = false;
            self.target = None;
        }
        if !self.installed {
            self.window = find_main_window(target.pid)?;
        }
        let value = self.call(
            "aelocTitleStart",
            &Self::start_args(&self.profile, map, scope, self.window),
        )?;
        self.object("aelocTitleStart", value)?;
        self.target = Some(target.clone());
        self.installed = true;
        Ok(())
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if !self.installed {
            return if enabled {
                Err("title-agent-not-installed".into())
            } else {
                Ok(())
            };
        }
        let value = self.call("aelocTitleEnable", &[json!(enabled)])?;
        let object = self.object("aelocTitleEnable", value)?;
        if enabled {
            self.redraw_until_presented(3, object.get("presentation").and_then(Value::as_u64));
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<RestoreReport, String> {
        if !self.installed {
            return Ok(RestoreReport::default());
        }
        self.drain_restore()
    }

    fn stats(&mut self) -> Result<TitleStats, String> {
        if !self.installed {
            return Ok(TitleStats {
                running: false,
                paused: true,
                ..TitleStats::default()
            });
        }
        let value = self.call("aelocTitleStats", &[])?;
        let object = self.object("aelocTitleStats", value)?;
        let number = |key: &str| object.get(key).and_then(Value::as_u64).unwrap_or(0);
        Ok(TitleStats {
            running: object
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            paused: object
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            panes: number("panes") as usize,
            patched: number("namePatched"),
            pending: number("pending") as usize,
            wake: object.get("wake").cloned(),
            errors: number("nameErrors"),
            error: object
                .get("nameErr")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default(),
        })
    }

    fn close(&mut self) -> bool {
        if self.installed
            && self
                .call("aelocTitleStop", &[])
                .and_then(|value| self.object("aelocTitleStop", value))
                .is_err()
        {
            return false;
        }
        self.installed = false;
        self.target = None;
        true
    }

    fn restore_saved(&mut self, records: &[TitleRecord]) -> Result<Option<RestoreReport>, String> {
        if records.is_empty() {
            return Ok(Some(RestoreReport::default()));
        }
        if !self.installed {
            return Err("title-agent-not-installed".into());
        }
        let value = self.call(
            "aelocTitleRestoreSaved",
            &[json!(records), json!(format!("0x{:X}", self.window))],
        )?;
        self.object("aelocTitleRestoreSaved", value)?;
        self.drain_restore().map(Some)
    }

    fn export_records(&self) -> Result<Vec<TitleRecord>, String> {
        if !self.installed {
            return Ok(Vec::new());
        }
        let value = self.call("aelocTitleExport", &[])?;
        let object = self.object("aelocTitleExport", value)?;
        let records = object
            .get("records")
            .cloned()
            .ok_or_else(|| "aelocTitleExport:records".to_owned())?;
        serde_json::from_value(records).map_err(|error| format!("aelocTitleExport:{error}"))
    }
}
