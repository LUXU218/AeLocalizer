use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use aelocalizer_dictionary::{AutoKind, AutoRow, DictStore};
use aelocalizer_engine_api::EngineStatus;
use aelocalizer_platform::{bridge, hosts::AeHost, settings};
use aelocalizer_translation::{
    AiConfig, AutoTerm, AutoTranslationResult, Cache, CancellationToken, MenuDefinition,
    translate_automatic_terms, unfit_automatic_menu_terms,
};
use serde_json::{Value, json};

use crate::{Error, dictionary::Dictionary, translation::make_translator};

const ENABLED_SETTING: &str = "translate_new_effects";

#[derive(Default)]
pub(crate) struct AutoTranslation {
    enabled: bool,
    session: Option<(AeHost, BTreeSet<String>)>,
    session_generation: u64,
    watch: Option<Watch>,
    job: Option<Job>,
    retry_after: Option<Instant>,
    service_blocked: bool,
    attempted: BTreeSet<String>,
    added_terms: BTreeMap<String, AutoTerm>,
    added_menus: Vec<MenuDefinition>,
    pending: Vec<(AutoTerm, String)>,
    pending_menus: Vec<MenuDefinition>,
    status: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuardEpoch {
    pub pid: u32,
    pub creation_time: u64,
    generation: u64,
}

impl GuardEpoch {
    pub fn ready(status: &EngineStatus, requested_generation: u64) -> Option<Self> {
        if !status.running()
            || !status.control_ready
            || !status.language_ready
            || status.pending
            || status.session_lost
            || status.generation < requested_generation
            || status.ack_gen != status.generation
            || status.applied_gen != status.generation
            || status
                .extra
                .get("channels")
                .is_none_or(|channels| channels["language"] != true)
        {
            return None;
        }
        Some(Self {
            pid: status.runtime_pid?,
            creation_time: status.runtime_ctime?,
            generation: status.generation,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdditionEpoch {
    session: u64,
    guard: GuardEpoch,
}

pub(crate) struct AddedEffect {
    pub host: AeHost,
    pub id: String,
    pub epoch: AdditionEpoch,
    pub capture: Value,
}

struct Watch {
    token: String,
    lease: PathBuf,
    output: PathBuf,
    sequence: u64,
    updated: Instant,
    cancel: CancellationToken,
    start: Option<Receiver<Result<Value, std::io::Error>>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = fs::remove_file(&self.lease);
        let _ = fs::remove_file(&self.output);
    }
}

struct Job {
    cancel: CancellationToken,
    output: Receiver<Result<(AutoTranslationResult, Vec<MenuDefinition>), String>>,
    origin: &'static str,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl AutoTranslation {
    pub fn new(root: &Path) -> Self {
        Self {
            enabled: settings::get(root, ENABLED_SETTING) == Some(Value::Bool(true)),
            ..Self::default()
        }
    }

    pub fn enable(&mut self, root: &Path, enabled: bool) -> Result<(), Error> {
        if !settings::put(root, ENABLED_SETTING, json!(enabled)) {
            return Err(Error::Input("无法保存自动补译设置"));
        }
        self.enabled = enabled;
        self.reset();
        Ok(())
    }

    pub fn reset(&mut self) {
        self.session = None;
        self.session_generation = self.session_generation.wrapping_add(1);
        self.watch = None;
        self.job = None;
        self.retry_after = None;
        self.attempted.clear();
        self.added_terms.clear();
        self.added_menus.clear();
        self.pending.clear();
        self.pending_menus.clear();
        self.status.clear();
    }

    pub fn reconfigured(&mut self) {
        self.service_blocked = false;
        self.reset();
    }

    pub fn update_session(&mut self, host: Option<AeHost>, effects: BTreeSet<String>) {
        let session = host.filter(|_| !effects.is_empty()).map(|mut host| {
            host.foreground = false;
            (host, effects)
        });
        if self.session != session {
            self.reset();
            self.session = session;
        }
    }

    pub fn tracks_session(&self) -> bool {
        self.enabled || self.session.is_some()
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn addition_epoch(
        &self,
        host: &AeHost,
        effect: &str,
        guard: GuardEpoch,
    ) -> Option<AdditionEpoch> {
        let (target, scope) = self.session.as_ref()?;
        (self.enabled
            && target.pid == host.pid
            && target.creation_time == host.creation_time
            && target.version == host.version
            && bridge::bridge_path(&target.image)
                .eq_ignore_ascii_case(&bridge::bridge_path(&host.image))
            && scope.contains(effect))
        .then_some(AdditionEpoch {
            session: self.session_generation,
            guard,
        })
    }

    pub fn accept_addition(
        &mut self,
        added: AddedEffect,
        guard: GuardEpoch,
        root: &Path,
        dictionary: &mut Dictionary,
        resolve_config: impl FnOnce() -> AiConfig,
        diag: &Path,
    ) -> Result<(), Error> {
        if self.addition_epoch(&added.host, &added.id, guard) != Some(added.epoch)
            || self.service_blocked
        {
            return Ok(());
        }
        let snapshot = menu_report(diag, &added.host);
        let (terms, menus) = captured_terms(
            &added.capture,
            &snapshot,
            &BTreeSet::from([added.id]),
            false,
        );
        for term in terms {
            self.added_terms.insert(row_key(&term), term);
        }
        for menu in menus {
            if !self.added_menus.contains(&menu) {
                self.added_menus.push(menu);
            }
        }
        self.start_additions(root, dictionary, resolve_config)
    }

    pub fn view(&self, available: bool) -> Value {
        let pending = self
            .pending
            .iter()
            .map(|(term, reason)| {
                json!({
                    "kind": term.kind, "effect": term.effect, "parameter": term.parameter,
                    "en": term.en, "reason": reason,
                })
            })
            .collect::<Vec<_>>();
        let status = if !self.status.is_empty() {
            self.status.as_str()
        } else if self.enabled && self.session.is_none() {
            "等待汉化引擎及参数名与下拉值通道就绪。"
        } else if self.enabled {
            "返回 AE 后开始识别当前合成中的效果。"
        } else {
            ""
        };
        json!({
            "available": available, "enabled": self.enabled, "running": self.job.is_some(),
            "canRetry": available && self.session.is_some() && self.job.is_none() && !pending.is_empty(),
            "pending": pending, "status": status,
        })
    }

    pub fn tick(
        &mut self,
        root: &Path,
        dictionary: &mut Dictionary,
        resolve_config: impl Fn() -> AiConfig,
        diag: &Path,
    ) -> Result<bool, Error> {
        let changed = self.finish(dictionary)?;
        if !self.enabled
            || self.session.is_none()
            || self.retry_after.is_some_and(|at| Instant::now() < at)
        {
            return Ok(changed);
        }
        self.start_additions(root, dictionary, &resolve_config)?;
        let (host, effects) = self.session.as_ref().expect("checked");
        if self.watch.is_none() {
            if aelocalizer_platform::hosts::foreground().is_some_and(|front| {
                front.pid == host.pid && front.creation_time == host.creation_time
            }) {
                self.watch = Some(Watch::start(root, host, effects)?);
                self.status = "正在连接 AE 的效果监听…".into();
            }
            return Ok(changed);
        }
        let watch = self.watch.as_mut().expect("checked");
        let report = match watch.poll() {
            Ok(report) => report,
            Err(error) => {
                self.watch = None;
                self.retry_after = Some(Instant::now() + Duration::from_secs(8));
                self.status = error;
                return Ok(changed);
            }
        };
        if self.job.is_none()
            && let Some(report) = report
        {
            if report["state"] == "watching" {
                if self.service_blocked {
                    return Ok(changed);
                }
                let (terms, menus) =
                    captured_terms(&report, &menu_report(diag, host), effects, true);
                if self.pending.is_empty() {
                    self.status = "正在监听当前合成中的效果。".into();
                }
                self.start_automatic(
                    root,
                    dictionary,
                    resolve_config,
                    "监听当前合成",
                    terms,
                    menus,
                )?;
            } else if self.pending.is_empty() {
                self.status = "等待 AE 打开可读取的合成。".into();
            }
        }
        Ok(changed)
    }

    fn start_additions(
        &mut self,
        root: &Path,
        dictionary: &mut Dictionary,
        resolve_config: impl FnOnce() -> AiConfig,
    ) -> Result<(), Error> {
        if self.job.is_some() || self.service_blocked || self.added_terms.is_empty() {
            return Ok(());
        }
        let terms = std::mem::take(&mut self.added_terms)
            .into_values()
            .collect();
        let menus = std::mem::take(&mut self.added_menus);
        self.start_automatic(root, dictionary, resolve_config, "新增效果", terms, menus)
    }

    fn start_automatic(
        &mut self,
        root: &Path,
        dictionary: &mut Dictionary,
        resolve_config: impl FnOnce() -> AiConfig,
        origin: &'static str,
        mut terms: Vec<AutoTerm>,
        menus: Vec<MenuDefinition>,
    ) -> Result<(), Error> {
        let keys = known_terms(dictionary.store()?);
        let pending: BTreeSet<_> = self.pending.iter().map(|(term, _)| row_key(term)).collect();
        terms.retain(|term| {
            let key = row_key(term);
            missing(term, &keys) && !self.attempted.contains(&key) && !pending.contains(&key)
        });
        if terms.is_empty() {
            return Ok(());
        }
        let config = resolve_config();
        if let Err(error) = config_ready(&config) {
            self.status = error.to_string();
            self.retry_after = Some(Instant::now() + Duration::from_secs(4));
            return Ok(());
        }
        let attempted = terms.iter().map(row_key).collect::<Vec<_>>();
        self.start(root, config, origin, move |_| Ok((terms, menus)))?;
        self.attempted.extend(attempted);
        Ok(())
    }

    pub fn translate_now(
        &mut self,
        root: &Path,
        dictionary: &mut Dictionary,
        config: AiConfig,
        diag: &Path,
    ) -> Result<(), Error> {
        let (host, effects) = self.session.clone().ok_or(Error::Input(
            "请先启动参数名与下拉值通道，并选择要补译的插件",
        ))?;
        let keys = known_terms(dictionary.store()?);
        let request_root = root.to_owned();
        let diag = diag.to_owned();
        self.start(root, config, "当前合成", move |cancel| {
            let report = bridge::request(
                &request_root,
                &host,
                "catalog",
                json!({"readScope":"composition","effectFilter":effects}),
                false,
                || cancel.is_cancelled(),
            )
            .map_err(|error| error.to_string())?;
            let (terms, menus) =
                captured_terms(&report, &menu_report(&diag, &host), &effects, true);
            Ok((
                terms
                    .into_iter()
                    .filter(|term| missing(term, &keys))
                    .collect(),
                menus,
            ))
        })?;
        self.service_blocked = false;
        Ok(())
    }

    pub fn retry_pending(
        &mut self,
        root: &Path,
        dictionary: &mut Dictionary,
        config: AiConfig,
    ) -> Result<(), Error> {
        if self.session.is_none() {
            return Err(Error::Input("请先启动参数名与下拉值通道"));
        }
        let keys = known_terms(dictionary.store()?);
        self.pending.retain(|(term, _)| missing(term, &keys));
        if self.pending.is_empty() {
            self.pending_menus.clear();
            self.status = "暂无待重试的词条。".into();
            return Ok(());
        }
        let terms = self.pending.iter().map(|(term, _)| term.clone()).collect();
        let menus = self.pending_menus.clone();
        self.start(root, config, "重试待处理", move |_| Ok((terms, menus)))?;
        self.service_blocked = false;
        Ok(())
    }

    fn start(
        &mut self,
        root: &Path,
        config: AiConfig,
        origin: &'static str,
        collect: impl FnOnce(&CancellationToken) -> Result<(Vec<AutoTerm>, Vec<MenuDefinition>), String>
        + Send
        + 'static,
    ) -> Result<(), Error> {
        if self.job.is_some() {
            return Err(Error::Input("补译正在进行"));
        }
        config_ready(&config)?;
        let mut translator = make_translator(config)?;
        translator.cache = Cache::open(root.join("ai-cache.json"));
        let cancel = translator.cancellation_token();
        let work_cancel = cancel.clone();
        let (send, output) = mpsc::channel();
        thread::Builder::new()
            .name("aelocalizer-auto-translate".into())
            .spawn(move || {
                let result = collect(&work_cancel).map(|(terms, menus)| {
                    let translated =
                        translate_automatic_terms(&mut translator, &terms, &menus, |_, _| {});
                    (translated, menus)
                });
                let _ = send.send(result);
            })?;
        self.status = "正在补译当前合成中的缺词…".into();
        self.job = Some(Job {
            cancel,
            output,
            origin,
        });
        Ok(())
    }

    fn finish(&mut self, dictionary: &mut Dictionary) -> Result<bool, Error> {
        let Some(job) = self.job.as_ref() else {
            return Ok(false);
        };
        let result = match job.output.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => Err("补译任务已中断".into()),
        };
        let origin = job.origin;
        self.job = None;
        let (mut result, menus) = match result {
            Ok(result) => result,
            Err(error) => {
                self.status = error;
                return Ok(false);
            }
        };
        self.service_blocked |= result.blocking_status != 0;
        let path = dictionary.path.clone();
        let store = dictionary.store()?;
        let mut overrides = store.auto_popup_entries();
        if let Some(scoped) = store.scoped_popup_overrides() {
            overrides.extend(scoped.clone());
        }
        let words = store
            .resolve()
            .iter()
            .map(|(key, row)| (key.clone(), row.zh.clone()))
            .chain(overrides)
            .collect();
        let unfit = unfit_automatic_menu_terms(&menus, &result.accepted, &words)
            .into_iter()
            .map(row_key)
            .collect::<BTreeSet<_>>();
        let keys = known_terms(store);
        let mut accepted = Vec::new();
        for (term, zh) in result.accepted {
            if unfit.contains(&row_key(&term)) {
                result
                    .pending
                    .push((term, "下拉译名超出当前 AE 的可用容量".into()));
            } else if missing(&term, &keys) {
                accepted.push(auto_row(&term, &zh));
            }
        }
        let unique = result
            .pending
            .iter()
            .map(|(term, _)| row_key(term))
            .collect::<BTreeSet<_>>();
        self.pending.retain(|(term, _)| {
            !unique.contains(&row_key(term))
                && accepted.iter().all(|row| row.scope_key() != row_key(term))
        });
        self.pending.extend(result.pending);
        for menu in menus {
            if !self.pending_menus.contains(&menu) {
                self.pending_menus.push(menu);
            }
        }
        self.pending_menus.retain(|menu| {
            self.pending.iter().any(|(term, _)| {
                term.kind == "enum"
                    && term.effect == menu.effect
                    && term.parameter == menu.parameter
            })
        });
        let saved = store
            .save_auto_batch(&path, accepted, origin)?
            .map_or(0, |batch| batch.count);
        self.status = if !result.message.is_empty() {
            format!("补译已保存 {saved} 条。{}", result.message)
        } else if saved > 0 || !self.pending.is_empty() {
            format!("补译已保存 {saved} 条，{} 条待处理。", self.pending.len())
        } else {
            "当前合成没有可补译的缺词。".into()
        };
        Ok(saved > 0)
    }
}

fn config_ready(config: &AiConfig) -> Result<(), Error> {
    if let Some(error) = config.validate().first() {
        return Err(Error::Settings(format!("请先配置翻译服务 · {error}")));
    }
    Ok(())
}

impl Watch {
    fn start(root: &Path, host: &AeHost, effects: &BTreeSet<String>) -> Result<Self, Error> {
        let dir = root.join("auto-watch");
        fs::create_dir_all(&dir)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let lease = dir.join(format!("{token}.lease"));
        let output = dir.join(format!("{token}.json"));
        fs::write(&lease, [])?;
        let cancel = CancellationToken::default();
        let mut watch = Self {
            token: token.clone(),
            lease,
            output,
            sequence: 0,
            updated: Instant::now(),
            cancel: cancel.clone(),
            start: None,
        };
        let fields = json!({"watch":{"token":token,"lease":bridge::bridge_path(&watch.lease),
            "output":bridge::bridge_path(&watch.output),"effects":effects,"includeExisting":true}});
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        let host = host.clone();
        thread::Builder::new()
            .name("aelocalizer-watch".into())
            .spawn(move || {
                let _ = send.send(bridge::request(
                    &root,
                    &host,
                    "watchEffects",
                    fields,
                    true,
                    || cancel.is_cancelled(),
                ));
            })?;
        watch.start = Some(receive);
        Ok(watch)
    }

    fn poll(&mut self) -> Result<Option<Value>, String> {
        fs::write(&self.lease, []).map_err(|error| error.to_string())?;
        if let Some(start) = &self.start {
            match start.try_recv() {
                Ok(Ok(_)) => {
                    self.start = None;
                    self.updated = Instant::now();
                }
                Ok(Err(error)) => return Err(error.to_string()),
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err("效果监听启动已中断".into()),
            }
        }
        if let Ok(bytes) = fs::read(&self.output)
            && let Ok(report) = serde_json::from_slice::<Value>(&bytes)
            && report["token"].as_str() == Some(&self.token)
            && let Some(sequence) = report["sequence"]
                .as_u64()
                .filter(|seq| *seq >= self.sequence)
        {
            if sequence > self.sequence {
                self.updated = Instant::now();
                self.sequence = sequence;
            }
            if self.updated.elapsed() < Duration::from_secs(12) {
                return Ok(Some(report));
            }
        }
        if self.updated.elapsed() >= Duration::from_secs(12) {
            return Err("AE 暂未返回监听结果，稍后重新连接。".into());
        }
        Ok(None)
    }
}

fn auto_row(term: &AutoTerm, zh: &str) -> AutoRow {
    let kind = match term.kind.as_str() {
        "enum" => AutoKind::Enum,
        "checkbox" => AutoKind::Checkbox,
        _ => AutoKind::Param,
    };
    AutoRow::new(kind, &term.effect, &term.parameter, &term.en, zh)
}

fn row_key(term: &AutoTerm) -> String {
    auto_row(term, "").scope_key()
}

fn known_terms(store: &DictStore) -> BTreeSet<String> {
    let scopes = store
        .scoped_popup_overrides()
        .into_iter()
        .flatten()
        .filter(|(_, zh)| !zh.is_empty())
        .map(|(key, _)| key.clone());
    store
        .resolve()
        .values()
        .filter(|row| !row.zh.is_empty())
        .map(|row| row.key.clone())
        .chain(store.auto_scope_entries().into_keys())
        .chain(scopes)
        .collect()
}

fn missing(term: &AutoTerm, keys: &BTreeSet<String>) -> bool {
    !keys.contains(&term.en) && !keys.contains(&row_key(term))
}

pub(crate) fn menu_report(path: &Path, host: &AeHost) -> Value {
    let report = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    report
        .filter(|report| {
            let target = &report["host"];
            target["pid"] == host.pid
                && target["ctime"] == host.creation_time
                && target["image"].as_str().is_some_and(|image| {
                    image
                        .replace('\\', "/")
                        .eq_ignore_ascii_case(&bridge::bridge_path(&host.image))
                })
        })
        .unwrap_or_default()
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 256
        && !value.contains(['\0', '\u{1f}', '\r', '\n', '|'])
}

fn good_label(value: &str) -> bool {
    valid_identity(value)
        && (2..=120).contains(&value.chars().count())
        && value.bytes().any(|ch| ch.is_ascii_alphabetic())
        && !value
            .chars()
            .any(|ch| matches!(ch, '\u{3400}'..='\u{9fff}'))
        && !value.starts_with('#')
}

fn captured_terms(
    payload: &Value,
    snapshot: &Value,
    scope: &BTreeSet<String>,
    include_other_painted_parameters: bool,
) -> (Vec<AutoTerm>, Vec<MenuDefinition>) {
    let list = |key| payload[key].as_array().into_iter().flatten();
    let mut terms = BTreeMap::new();
    let mut owners = BTreeSet::new();
    let mut observed: BTreeSet<_> = list("observedEffects")
        .filter_map(Value::as_str)
        .filter(|effect| scope.contains(*effect))
        .map(str::to_owned)
        .collect();
    let mut add = |kind: &str, effect: &str, parameter: &str, en: &str, display_verified: bool| {
        let en = en.trim();
        if valid_identity(effect)
            && valid_identity(parameter)
            && good_label(en)
            && scope.contains(effect)
        {
            let term = AutoTerm {
                kind: kind.into(),
                effect: effect.into(),
                parameter: parameter.into(),
                en: en.into(),
                display_verified,
            };
            terms.insert(row_key(&term), term);
        }
    };
    for row in list("parameters") {
        let Some(en) = row["name"].as_str() else {
            continue;
        };
        let Some([effect, parameter]) = row["id"]
            .as_str()
            .and_then(|id| serde_json::from_str::<[String; 2]>(id).ok())
        else {
            continue;
        };
        if !scope.contains(&effect) || !valid_identity(&parameter) {
            continue;
        }
        observed.insert(effect.clone());
        owners.insert((effect.clone(), parameter.clone()));
        add("param", &effect, &parameter, en, false);
    }
    for row in snapshot["rows"].as_array().into_iter().flatten() {
        if let (Some(kind @ ("param" | "checkbox")), Some(effect), Some(parameter), Some(en)) = (
            row["kind"].as_str(),
            row["effect"].as_str(),
            row["parameter"].as_str(),
            row["en"].as_str(),
        ) && observed.contains(effect)
            && row["painted"] == true
            && (include_other_painted_parameters
                || owners.contains(&(effect.into(), parameter.into())))
        {
            owners.insert((effect.into(), parameter.into()));
            add(kind, effect, parameter, en, true);
        }
    }
    let menus = snapshot["popup_definitions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| serde_json::from_value::<MenuDefinition>(row.clone()).ok())
        .filter(|menu| {
            owners.contains(&(menu.effect.clone(), menu.parameter.clone()))
                && menu.options.len() >= 2
                && menu.capacity > 0
                && matches!(menu.encoding.as_str(), "gbk" | "mbcs" | "utf8" | "utf-8")
                && menu
                    .options
                    .iter()
                    .all(|option| !option.contains(['|', '\0']))
        })
        .collect::<Vec<_>>();
    for menu in &menus {
        for en in &menu.options {
            add("enum", &menu.effect, &menu.parameter, en, menu.display_only);
        }
    }
    for row in snapshot["scopes"].as_array().into_iter().flatten() {
        if let (Some(effect), Some(parameter), Some(en)) = (
            row["effect"].as_str(),
            row["parameter"].as_str(),
            row["en"].as_str(),
        ) && owners.contains(&(effect.into(), parameter.into()))
            && row["source"] == "paint"
        {
            add("enum", effect, parameter, en, true);
        }
    }
    (terms.into_values().collect(), menus)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EFFECT: &str = "BCC_DUALGRADIENT";

    fn guard_status() -> EngineStatus {
        serde_json::from_value(json!({
            "protocol": "aeloc-managed-guard/1", "control_version":1,
            "control_ready":true, "ready":true, "language_ready":true,
            "phase":"running", "mode":"on", "state":"on",
            "runtime_pid":42, "runtime_ctime":101, "request_id":"on-7",
            "generation":7, "ack_gen":7, "applied_gen":7, "pending":false,
            "session_lost":false, "extra":{"channels":{"language":true}},
        }))
        .unwrap()
    }

    fn added_capture() -> Value {
        json!({"parameters":[
            {"id":"[\"BCC_DUALGRADIENT\",\"BCC_DUALGRADIENT-1000\"]","name":"Color 1"},
            {"id":"[\"BCC_DUALGRADIENT\",\"BCC_DUALGRADIENT-1000\"]","name":"Color 1"},
            {"id":"[\"Unselected\",\"Unselected-001\"]","name":"Excluded Foreign Parameter"},
        ]})
    }

    #[test]
    fn quick_add_requires_the_same_ready_guard_and_automatic_session() {
        let mut status = guard_status();
        assert!(GuardEpoch::ready(&status, 7).is_some());
        assert!(GuardEpoch::ready(&status, 8).is_none());
        status.pending = true;
        assert!(GuardEpoch::ready(&status, 7).is_none());
        status.pending = false;
        status.applied_gen = 6;
        assert!(GuardEpoch::ready(&status, 7).is_none());
        status.applied_gen = 7;
        status
            .extra
            .insert("channels".into(), json!({"language":false}));
        assert!(GuardEpoch::ready(&status, 7).is_none());
    }

    #[test]
    fn quick_add_translates_without_waiting_for_watch_and_shares_deduplication() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let diag = &root.join("label_diagnostics.json");
        let mut dictionary = Dictionary::new(root);
        let mut auto = AutoTranslation::default();
        let mut status = guard_status();
        let guard = GuardEpoch::ready(&status, 7).unwrap();
        let host = AeHost {
            pid: 61,
            creation_time: 351,
            image: "C:/test/AfterFX.exe".into(),
            version: Some("24.1.0.78".into()),
            editor_visible: true,
            foreground: true,
        };
        let scope = BTreeSet::from([EFFECT.to_owned()]);
        auto.update_session(Some(host.clone()), scope.clone());
        assert!(auto.addition_epoch(&host, EFFECT, guard).is_none());
        auto.enable(root, true).unwrap();
        auto.update_session(Some(host.clone()), scope.clone());
        assert!(auto.addition_epoch(&host, "Unselected", guard).is_none());
        let restarted = AeHost {
            creation_time: 352,
            ..host.clone()
        };
        assert!(auto.addition_epoch(&restarted, EFFECT, guard).is_none());
        let epoch = auto.addition_epoch(&host, EFFECT, guard).unwrap();
        let addition = || AddedEffect {
            host: host.clone(),
            id: EFFECT.into(),
            epoch,
            capture: added_capture(),
        };

        status.generation = 8;
        status.ack_gen = 8;
        status.applied_gen = 8;
        let next_guard = GuardEpoch::ready(&status, 8).unwrap();
        auto.accept_addition(
            addition(),
            next_guard,
            root,
            &mut dictionary,
            || panic!("stale guard"),
            diag,
        )
        .unwrap();
        assert!(auto.added_terms.is_empty() && auto.job.is_none());

        let local_config = || AiConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "offline".into(),
            api_key: "offline".into(),
            ..Default::default()
        };
        auto.accept_addition(addition(), guard, root, &mut dictionary, local_config, diag)
            .unwrap();
        assert!(auto.watch.is_none());
        assert_eq!(auto.job.as_ref().unwrap().origin, "新增效果");
        assert_eq!(auto.attempted.len(), 1);

        // Another successful add can arrive while the first translation runs.
        auto.accept_addition(
            addition(),
            guard,
            root,
            &mut dictionary,
            || panic!("worker already running"),
            diag,
        )
        .unwrap();
        assert_eq!(auto.added_terms.len(), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while auto.job.is_some() {
            assert!(
                Instant::now() < deadline,
                "local translation did not finish"
            );
            auto.finish(&mut dictionary).unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        auto.start_additions(root, &mut dictionary, || panic!("duplicate add"))
            .unwrap();
        let (terms, menus) = captured_terms(&added_capture(), &Value::Null, &scope, true);
        auto.start_automatic(
            root,
            &mut dictionary,
            || panic!("duplicate watch row"),
            "监听当前合成",
            terms,
            menus,
        )
        .unwrap();
        let history = dictionary.store().unwrap().auto_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].count, 1);
        assert_eq!(history[0].origin, "新增效果");
        assert_eq!(
            dictionary
                .store()
                .unwrap()
                .auto_scope_entries()
                .values()
                .next()
                .unwrap()
                .0,
            "颜色 1"
        );

        auto.reconfigured();
        auto.update_session(Some(host.clone()), scope);
        auto.accept_addition(
            addition(),
            guard,
            root,
            &mut dictionary,
            || panic!("stale automatic session"),
            diag,
        )
        .unwrap();
        assert!(auto.added_terms.is_empty() && auto.job.is_none());
    }

    #[test]
    fn live_menu_terms_keep_the_observed_effect_and_parameter_scope() {
        let capture = json!({
            "observedEffects":["S_Shake","Unchecked"],
            "parameters":[
                {"id":"[\"S_Shake\",\"S_Shake-0001\"]","name":"Amplitude"},
                {"id":"[\"Unchecked\",\"Unchecked-0001\"]","name":"Intensity"},
            ],
        });
        let snapshot = json!({
            "rows":[{"kind":"param","effect":"S_Shake","parameter":"S_Shake-0099",
                "en":"Other Control","painted":true}],
            "popup_definitions":[
                {"effect":"S_Shake","parameter":"S_Shake-0001","options":["Union","Center"],
                    "encoding":"utf8","capacity":16,"display_only":true},
                {"effect":"Unchecked","parameter":"Unchecked-0001","options":["Union","Center"],
                    "encoding":"utf8","capacity":16,"display_only":true},
            ]
        });
        let scope = BTreeSet::from(["S_Shake".into()]);
        let (terms, menus) = captured_terms(&capture, &snapshot, &scope, true);
        assert_eq!(terms.len(), 4);
        let (terms, menus_for_addition) = captured_terms(&capture, &snapshot, &scope, false);
        assert_eq!(menus_for_addition, menus);
        assert_eq!(menus.len(), 1);
        assert_eq!(terms.len(), 3);
        assert!(terms.iter().all(|term| term.effect == "S_Shake"));
        assert!(
            terms
                .iter()
                .any(|term| term.en == "Union" && term.kind == "enum")
        );
    }
}
