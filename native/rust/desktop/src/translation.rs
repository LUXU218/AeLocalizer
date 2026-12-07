use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};

use aelocalizer_core::inventory::Inventory;
use aelocalizer_dictionary::{DictStore, Layer, LayerEntries, Resolution};
use aelocalizer_platform::{secrets::KeyStore, settings};
use aelocalizer_translation::{
    AiConfig, Cache, CancellationToken, ChatClient, Glossary, GlossaryTerm, MenuDefinition,
    Message, Progress, RawEntry, TermContext, TranslateRequest, TranslateResult, Translator,
    mask_key, provider_presets, run_gates, was_historical_translation,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Dictionary, Error, capture,
    names::{self, Lookup, NameRow},
    translation_observed,
};

#[derive(Clone, Serialize)]
struct DraftRow {
    en: String,
    zh: String,
    status: String,
    reason: String,
}

#[cfg(test)]
mod dictionary_lifecycle_tests {
    use std::fs;

    use aelocalizer_dictionary::{DictStore, Error as DictionaryError};

    use super::*;
    use crate::{Command, Workbench};

    #[test]
    fn clear_stops_supplement_and_drops_drafts_while_undo_preserves_later_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(settings::put(root, "translate_new_effects", json!(true)));
        let engine_dir = root.join("engine_dict");
        fs::create_dir(&engine_dir).unwrap();
        let popup = engine_dir.join("scoped_popup.json");
        let popup_key = "S_Glow\u{1f}Mode\u{1f}On";
        fs::write(
            &popup,
            serde_json::to_vec(&json!({popup_key: "启用"})).unwrap(),
        )
        .unwrap();
        let derived = engine_dir.join("extra_overrides.json");
        let unrelated = engine_dir.join("custom.json");
        fs::write(&derived, "{}").unwrap();
        fs::write(&unrelated, "{}").unwrap();

        let mut app = Workbench::with_installs(root.to_owned(), Vec::new(), false);
        app.handle(Command::SaveWord {
            key: "Before".into(),
            zh: "旧词".into(),
        })
        .unwrap();
        app.translation.draft.push(DraftRow {
            en: "Mocha AE".into(),
            zh: "人工校订".into(),
            status: "ok".into(),
            reason: String::new(),
        });
        let cleared = app.handle(Command::StopAndClearDictionary).unwrap();
        assert_eq!(cleared["canUndoClear"], true);
        assert_eq!(
            settings::get(root, "translate_new_effects"),
            Some(json!(false))
        );
        assert_eq!(
            app.handle(Command::PollTranslation).unwrap()["draftCount"],
            0
        );
        assert!(!popup.exists());
        assert!(!derived.exists());
        assert!(unrelated.is_file());

        let store_path = root.join("store.json");
        let mut newer = DictStore::load(&store_path).unwrap();
        assert!(!newer.resolve().contains_key("Before"));
        newer.upsert_user("After", "新词", Some(true));
        newer.save(&store_path).unwrap();
        let restored = app.handle(Command::UndoClearDictionary).unwrap();
        assert_eq!(restored["canUndoClear"], false);
        let restored = DictStore::load(&store_path).unwrap();
        assert_eq!(restored.resolve()["Before"].zh, "旧词");
        assert_eq!(restored.resolve()["After"].zh, "新词");
        assert_eq!(
            restored.scoped_popup_overrides().unwrap()[popup_key],
            "启用"
        );
        assert_eq!(
            settings::get(root, "translate_new_effects"),
            Some(json!(false))
        );
    }

    #[test]
    fn clear_rejects_a_busy_translation_and_an_outdated_dictionary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(settings::put(root, "translate_new_effects", json!(true)));
        let mut app = Workbench::with_installs(root.to_owned(), Vec::new(), false);
        app.handle(Command::SaveWord {
            key: "Before".into(),
            zh: "旧词".into(),
        })
        .unwrap();
        *app.translation.connection.lock().unwrap() = ConnectionCheck::Checking;
        assert!(matches!(
            app.handle(Command::StopAndClearDictionary),
            Err(Error::Input(_))
        ));
        assert_eq!(
            settings::get(root, "translate_new_effects"),
            Some(json!(true))
        );
        *app.translation.connection.lock().unwrap() = ConnectionCheck::Idle;

        let store_path = root.join("store.json");
        let mut newer = DictStore::load(&store_path).unwrap();
        newer.upsert_user("After", "新词", Some(true));
        newer.save(&store_path).unwrap();
        assert!(matches!(
            app.handle(Command::StopAndClearDictionary),
            Err(Error::Dictionary(DictionaryError::ConcurrentUpdate)),
        ));
        let current = DictStore::load(&store_path).unwrap();
        assert_eq!(current.resolve()["Before"].zh, "旧词");
        assert_eq!(current.resolve()["After"].zh, "新词");
        assert!(!current.clear_undo_available(&root.join("dictionary-clear-undo.json")));
    }
}

#[derive(Default)]
struct JobState {
    progress: Progress,
    text: String,
    finished: bool,
    result: Option<Box<TranslateResult>>,
}

struct Running {
    token: CancellationToken,
    state: Arc<Mutex<JobState>>,
    retry: bool,
    local: BTreeMap<String, String>,
}

#[derive(Default)]
enum ConnectionCheck {
    #[default]
    Idle,
    Checking,
    Finished(Result<String, String>),
}

pub(crate) struct Translation {
    root: PathBuf,
    config: AiConfig,
    job: Option<Running>,
    connection: Arc<Mutex<ConnectionCheck>>,
    draft: Vec<DraftRow>,
    draft_base: BTreeMap<String, Option<Resolution>>,
    draft_contexts: BTreeMap<String, TermContext>,
    draft_menus: Vec<MenuDefinition>,
    summary: String,
    issue: String,
    stale: bool,
}

impl Translation {
    pub fn new(root: &Path) -> Self {
        let key = KeyStore::new(root).load_key();
        let config = AiConfig::from_workbench_settings(&settings::load(root), key);
        Self {
            root: root.to_path_buf(),
            config,
            job: None,
            connection: Arc::new(Mutex::new(ConnectionCheck::Idle)),
            draft: Vec::new(),
            draft_base: BTreeMap::new(),
            draft_contexts: BTreeMap::new(),
            draft_menus: Vec::new(),
            summary: String::new(),
            issue: String::new(),
            stale: false,
        }
    }

    pub fn invalidate(&mut self) {
        self.finish();
        if !self.draft.is_empty() || self.running() {
            self.stale = true;
        }
    }

    pub fn resolved_config(&self) -> AiConfig {
        self.config.resolved()
    }

    pub fn test_connection(&mut self) -> Result<Value, Error> {
        if self.running()
            || matches!(
                *self.connection.lock().expect("connection check"),
                ConnectionCheck::Checking
            )
        {
            return Err(Error::Input("当前有任务正在进行"));
        }
        let config = self.config.resolved();
        if let Some(problem) = config.validate().first() {
            return Err(Error::Settings(format!("请先配置翻译服务 · {problem}")));
        }
        *self.connection.lock().expect("connection check") = ConnectionCheck::Checking;
        let shared = Arc::clone(&self.connection);
        let worker = thread::Builder::new()
            .name("aeloc-connection-check".into())
            .spawn(move || {
                let model = config.model.clone();
                let result = ChatClient::new(config)
                    .and_then(|client| {
                        client.chat(
                            &[
                                Message::new("system", "Reply with OK."),
                                Message::new("user", "OK"),
                            ],
                            16,
                        )
                    })
                    .map(|reply| {
                        let model = if reply.model.is_empty() {
                            &model
                        } else {
                            &reply.model
                        };
                        format!("连接成功 · {model} · {:.1}s", reply.elapsed)
                    })
                    .map_err(|error| error.to_string());
                *shared.lock().expect("connection check") = ConnectionCheck::Finished(result);
            });
        if let Err(error) = worker {
            *self.connection.lock().expect("connection check") = ConnectionCheck::Idle;
            return Err(error.into());
        }
        Ok(self.connection_state())
    }

    pub fn connection_state(&self) -> Value {
        match &*self.connection.lock().expect("connection check") {
            ConnectionCheck::Idle => json!({ "state": "idle" }),
            ConnectionCheck::Checking => json!({ "state": "checking" }),
            ConnectionCheck::Finished(Ok(message)) => json!({ "state": "ok", "message": message }),
            ConnectionCheck::Finished(Err(message)) => {
                json!({ "state": "error", "message": message })
            }
        }
    }

    pub fn settings(&self) -> Value {
        let store = KeyStore::new(&self.root);
        let api_key = store.load_key();
        let config = self.config.resolved();
        let providers: Vec<_> = provider_presets()
            .iter()
            .map(|preset| {
                json!({
                    "key": preset.key, "label": preset.label, "model": preset.default_model,
                    "baseUrl": preset.base_url, "needsKey": preset.needs_key,
                    "models": preset.models, "note": preset.note,
                })
            })
            .collect();
        json!({
            "providers": providers,
            "provider": config.provider,
            "baseUrl": config.base_url,
            "model": config.model,
            "temperature": config.temperature,
            "batch": config.batch_size,
            "concurrency": config.concurrency,
            "budget": config.budget_usd,
            "useCache": config.use_cache,
            "hasKey": !api_key.is_empty(),
            "keySaved": store.has_key(),
            "keyMasked": mask_key(&api_key),
            "keyCanRestore": store.has_previous(),
            "cacheEntries": Cache::open(self.root.join("ai-cache.json")).len(),
        })
    }

    pub fn save_settings(
        &mut self,
        mut config: AiConfig,
        key: Option<String>,
    ) -> Result<Value, Error> {
        let store = KeyStore::new(&self.root);
        if let Some(key) = key {
            let key = key.trim();
            if key.is_empty() {
                store.clear_key();
                self.config.api_key.clear();
            } else {
                store
                    .save_key(key, true)
                    .map_err(|error| Error::Settings(error.to_string()))?;
                self.config.api_key = key.to_owned();
            }
        }
        if self.config.api_key.is_empty() {
            self.config.api_key = store.load_key();
        }
        config.api_key = self.config.api_key.clone();
        let saved = settings::merge(&self.root, &config.workbench_settings());
        self.config = config;
        let mut view = self.settings();
        view["saved"] = json!(saved);
        Ok(view)
    }

    pub fn start(
        &mut self,
        names: Vec<String>,
        mut contexts: BTreeMap<String, TermContext>,
        menus: Vec<MenuDefinition>,
        explicit: bool,
        retry: bool,
        dictionary: &mut Dictionary,
    ) -> Result<Value, Error> {
        self.require_idle()?;
        self.finish();
        let config = self.config.resolved();
        let names: Vec<String> = names
            .into_iter()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        if names.is_empty() {
            return Err(Error::Input("勾选的插件没有待译条目"));
        }
        for name in &names {
            if retry && let Some(original) = self.draft_contexts.get(name) {
                contexts.insert(name.clone(), original.clone());
            } else {
                contexts.entry(name.clone()).or_insert_with(|| TermContext {
                    kind: "effect".into(),
                    ..TermContext::default()
                });
            }
        }
        let local = if explicit {
            BTreeMap::new()
        } else {
            continuum_translations(&contexts)?
        };
        let remote: Vec<_> = names
            .iter()
            .filter(|en| !local.contains_key(*en))
            .cloned()
            .collect();
        let problem = if remote.is_empty() || stub_enabled() {
            None
        } else {
            config
                .validate()
                .first()
                .map(|message| format!("请先配置翻译服务 · {message}"))
        };
        if local.is_empty()
            && let Some(problem) = problem
        {
            return Err(Error::Settings(problem));
        }
        let excluded: BTreeSet<_> = names.iter().map(String::as_str).collect();
        let mut glossary = Glossary::new();
        let resolved = dictionary.reload()?.resolve();
        for (en, row) in resolved {
            let zh = row.zh.trim();
            let en = en.trim();
            if zh.is_empty()
                || zh.chars().count() > 12
                || en.is_empty()
                || en.split_whitespace().count() > 4
                || zh.eq_ignore_ascii_case(en)
                || was_historical_translation(en, zh)
                || (explicit && excluded.contains(en))
            {
                continue;
            }
            glossary.insert(
                en.to_owned(),
                GlossaryTerm {
                    zh: zh.to_owned(),
                    strict: false,
                },
            );
        }

        let translator = if remote.is_empty() || problem.is_some() {
            None
        } else {
            Some(make_translator(config)?)
        };
        if !retry {
            let lookup = Lookup::new(resolved);
            self.draft_base = names
                .iter()
                .map(|name| (name.clone(), lookup.get(name).cloned()))
                .collect();
            self.draft_contexts = contexts.clone();
            self.draft_menus = menus;
            self.stale = false;
        }
        let Some(mut translator) = translator else {
            let mut result = TranslateResult::default();
            if let Some(problem) = problem {
                result.pending = remote.into_iter().map(|en| (en, problem.clone())).collect();
                result.errors.push(problem);
            }
            result.progress.total = names.len();
            result.progress.done = local.len();
            self.job = Some(Running {
                token: CancellationToken::default(),
                state: Arc::new(Mutex::new(JobState {
                    progress: result.progress.clone(),
                    finished: true,
                    result: Some(Box::new(result)),
                    ..JobState::default()
                })),
                retry,
                local,
            });
            return Ok(self.poll());
        };
        translator.cache = Cache::open(self.root.join("ai-cache.json"));
        translator.glossary = glossary;
        let token = translator.cancellation_token();
        let request = TranslateRequest {
            names: remote,
            contexts,
            ..TranslateRequest::default()
        };
        let state = Arc::new(Mutex::new(JobState {
            progress: Progress {
                total: names.len(),
                message: "正在统计待译条目…".into(),
                ..Progress::default()
            },
            text: "正在统计待译条目…".into(),
            ..JobState::default()
        }));
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            let outcome = translator.translate(request, |progress| {
                if let Ok(mut state) = shared.lock() {
                    state.progress = progress.clone();
                    state.text = format!(
                        "{}/{} · {}",
                        progress.done, progress.total, progress.message
                    );
                }
            });
            let result = match outcome {
                Ok(result) => result,
                Err(interrupted) => *interrupted.result,
            };
            if let Ok(mut state) = shared.lock() {
                state.progress = result.progress.clone();
                state.text = if result.progress.message.is_empty() {
                    "翻译任务未完成".into()
                } else {
                    result.progress.message.clone()
                };
                state.result = Some(Box::new(result));
                state.finished = true;
            }
        });
        self.job = Some(Running {
            token,
            state,
            retry,
            local,
        });
        Ok(self.snapshot())
    }

    pub fn poll(&mut self) -> Value {
        self.finish();
        self.snapshot()
    }

    pub(crate) fn retry_names(
        &mut self,
        dictionary: &mut Dictionary,
    ) -> Result<Vec<String>, Error> {
        self.require_idle()?;
        self.finish();
        let mut names: Vec<_> = self.retryable_rows().map(|row| row.en.clone()).collect();
        if names.is_empty() {
            return Ok(names);
        }
        let store = dictionary.reload()?;
        let protected = self.protected_observations(store);
        let resolved = store.resolve();
        let lookup = Lookup::new(resolved);
        let finished: BTreeSet<_> = names
            .iter()
            .filter(|en| {
                let current = lookup.get(en);
                self.blocked_observation(en, protected.as_ref())
                    || self
                        .draft_base
                        .get(*en)
                        .is_some_and(|base| base.as_ref() != current)
                        && current.is_some_and(|row| {
                            row.locked || row.zh.to_lowercase() != en.to_lowercase()
                        })
            })
            .cloned()
            .collect();
        if !finished.is_empty() {
            names.retain(|en| !finished.contains(en));
            self.draft.retain(|row| !finished.contains(&row.en));
            self.draft_base.retain(|en, _| !finished.contains(en));
            self.draft_contexts.retain(|en, _| !finished.contains(en));
            self.summary = format!(
                "已有译文 {} 条 · 待处理 {} 条",
                finished.len(),
                self.draft.len() - acceptable_count(&self.draft)
            );
        }
        Ok(names)
    }

    fn retryable_rows(&self) -> impl Iterator<Item = &DraftRow> {
        self.draft.iter().filter(|row| {
            !self.stale
                && row.zh.is_empty()
                && row.status != "conflict"
                && !row.en.trim().is_empty()
        })
    }

    fn protected_observations(&self, store: &DictStore) -> Option<BTreeSet<String>> {
        if self.draft_contexts.values().any(is_observed) {
            translation_observed::protected_labels(store, &self.root)
        } else {
            Some(BTreeSet::new())
        }
    }

    fn blocked_observation(&self, en: &str, protected: Option<&BTreeSet<String>>) -> bool {
        self.draft_contexts.get(en).is_some_and(is_observed)
            && protected.is_none_or(|labels| labels.contains(&en.trim().to_lowercase()))
    }

    fn finish(&mut self) {
        if let Some(result) = self.take_result() {
            let job = self.job.as_mut().expect("completed translation");
            let retry = job.retry;
            let local = std::mem::take(&mut job.local);
            self.apply_result(&result, retry, local);
        }
    }

    pub fn cancel(&mut self) -> Value {
        if let Some(job) = &self.job {
            job.token.cancel();
        }
        self.snapshot()
    }

    pub(crate) fn reset_draft_after_dictionary_clear(&mut self) {
        self.job = None;
        self.draft.clear();
        self.draft_base.clear();
        self.draft_contexts.clear();
        self.draft_menus.clear();
        self.summary.clear();
        self.issue.clear();
        self.stale = false;
    }

    pub fn discard(&mut self) -> Result<Value, Error> {
        self.require_idle()?;
        self.finish();
        let count = self.draft.len();
        self.draft.clear();
        self.draft_base.clear();
        self.draft_contexts.clear();
        self.draft_menus.clear();
        self.issue.clear();
        self.stale = false;
        self.summary = if count == 0 {
            "没有待丢弃的草稿".into()
        } else {
            format!("已丢弃 {count} 条草稿")
        };
        Ok(self.snapshot())
    }

    pub fn restore_key(&mut self) -> Result<Value, Error> {
        let store = KeyStore::new(&self.root);
        let key = store.restore_previous();
        if key.is_empty() {
            return Err(Error::Settings("没有可恢复的旧 Key".into()));
        }
        self.config.api_key = key;
        Ok(self.settings())
    }

    pub fn edit(
        &mut self,
        key: &str,
        zh: &str,
        dictionary: &mut Dictionary,
    ) -> Result<Value, Error> {
        self.require_idle()?;
        self.finish();
        let zh = zh.trim();
        let row = self
            .draft
            .iter_mut()
            .find(|row| row.en == key)
            .ok_or(Error::Input("未找到该草稿条目"))?;
        if row.zh == zh {
            return Ok(self.snapshot());
        }
        if row.status == "conflict" {
            let resolved = dictionary.reload()?.resolve();
            let lookup = Lookup::new(resolved);
            self.draft_base
                .insert(key.to_owned(), lookup.get(key).cloned());
        }
        row.zh = zh.to_owned();
        row.status = if zh.is_empty() { "pending" } else { "ok" }.into();
        row.reason.clear();
        Ok(self.snapshot())
    }

    pub fn accept(&mut self, dictionary: &mut Dictionary) -> Result<Value, Error> {
        self.require_idle()?;
        self.finish();
        let store = dictionary.reload()?;
        let protected = self.protected_observations(store);
        let resolved = store.resolve();
        let lookup = Lookup::new(resolved);
        let mut remaining = Vec::new();
        let mut accepted_rows = Vec::new();
        let mut target_counts = BTreeMap::new();
        for row in &self.draft {
            if row.zh.is_empty() || row.status == "conflict" {
                remaining.push(row.clone());
                continue;
            }
            let current = lookup.get(&row.en);
            let protected = self.blocked_observation(&row.en, protected.as_ref());
            if protected
                || self
                    .draft_base
                    .get(&row.en)
                    .is_some_and(|base| base.as_ref() != current)
            {
                remaining.push(DraftRow {
                    status: "conflict".into(),
                    reason: if protected {
                        "无法确认该词条仍可写入普通词典".into()
                    } else {
                        "生成草稿后该词条已有改动".into()
                    },
                    ..row.clone()
                });
                continue;
            }
            let menu = self
                .draft_contexts
                .get(&row.en)
                .is_some_and(|context| context.kind == "enum");
            if menu && let Some(reason) = self.menu_draft_rejection(row) {
                remaining.push(DraftRow {
                    status: "conflict".into(),
                    reason,
                    ..row.clone()
                });
                continue;
            }
            let target = current
                .filter(|row| !menu && matches!(row.layer, Layer::User | Layer::UserLocked))
                .map_or(row.en.as_str(), |row| row.key.as_str());
            *target_counts.entry(target).or_insert(0) += 1;
            accepted_rows.push((row, target));
        }
        let target_key = |row: &DraftRow, target: &str| {
            if target_counts[target] == 1 {
                target.to_owned()
            } else {
                row.en.clone()
            }
        };
        let candidates: LayerEntries = accepted_rows
            .iter()
            .map(|(row, target)| (target_key(row, target), row.zh.clone()))
            .collect();
        let unfit = self.unfit_menus(store, &candidates);
        let mut entries = LayerEntries::new();
        let mut accepted = 0;
        for (row, target) in accepted_rows {
            let context = self.draft_contexts.get(&row.en);
            if context.is_some_and(|context| {
                context.kind == "enum"
                    && unfit.contains(&(context.effect.as_str(), context.parameter.as_str()))
            }) {
                remaining.push(DraftRow {
                    status: "conflict".into(),
                    reason: "下拉译名超出当前 AE 的可用容量".into(),
                    ..row.clone()
                });
            } else {
                entries.insert(target_key(row, target), row.zh.clone());
                accepted += 1;
            }
        }
        if !entries.is_empty() {
            dictionary.save_draft_words(entries)?;
        }
        let remaining_keys: BTreeSet<_> = remaining.iter().map(|row| &row.en).collect();
        self.draft_base.retain(|en, _| remaining_keys.contains(en));
        self.draft_contexts
            .retain(|en, _| remaining_keys.contains(en));
        self.draft = remaining;
        self.summary = format!("已接受 {accepted} 条到我的词典");
        if self.draft.is_empty() {
            self.issue.clear();
        } else {
            self.summary
                .push_str(&format!(" · 待处理 {} 条", self.draft.len()));
            if !self.issue.is_empty() {
                self.summary.push_str(" · ");
                self.summary.push_str(&self.issue);
            }
        }
        Ok(self.snapshot())
    }

    fn menu_draft_rejection(&self, row: &DraftRow) -> Option<String> {
        if row.zh.chars().count() > 120 || row.zh.contains(['\r', '\n', '\t']) {
            return Some("下拉译名不能包含换行或制表符，且最多 120 字".into());
        }
        run_gates(
            &[RawEntry::new(&row.en, &row.zh)],
            None,
            &Glossary::new(),
            0,
            &self.draft_contexts,
        )
        .entries
        .into_iter()
        .find(|entry| !entry.accepted())
        .map(|entry| entry.reason)
    }

    fn unfit_menus(&self, store: &DictStore, candidates: &LayerEntries) -> BTreeSet<(&str, &str)> {
        if self.draft_menus.iter().all(|menu| menu.display_only) {
            return BTreeSet::new();
        }
        let words = store
            .resolve()
            .iter()
            .map(|(en, row)| (en.clone(), row.zh.clone()))
            .chain(store.auto_popup_entries())
            .chain(capture::current_overrides(store, &self.root).unwrap_or_default())
            .chain(candidates.clone())
            .collect();
        self.draft_menus
            .iter()
            .filter(|menu| !menu.display_only && !menu.fits(&words))
            .map(|menu| (menu.effect.as_str(), menu.parameter.as_str()))
            .collect()
    }

    pub(crate) fn running(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| !job.state.lock().expect("translation state").finished)
    }

    pub(crate) fn busy(&self) -> bool {
        self.running()
            || matches!(
                *self.connection.lock().expect("connection check"),
                ConnectionCheck::Checking
            )
    }

    fn require_idle(&self) -> Result<(), Error> {
        if self.busy() {
            return Err(Error::Input("有翻译任务正在进行，请稍候"));
        }
        Ok(())
    }

    fn take_result(&mut self) -> Option<Box<TranslateResult>> {
        let job = self.job.as_ref()?;
        let mut state = job.state.lock().expect("translation state");
        state.finished.then(|| state.result.take()).flatten()
    }

    fn apply_result(
        &mut self,
        result: &TranslateResult,
        retry: bool,
        local: BTreeMap<String, String>,
    ) {
        let mut rows: BTreeMap<String, DraftRow> = if retry {
            std::mem::take(&mut self.draft)
                .into_iter()
                .map(|row| (row.en.clone(), row))
                .collect()
        } else {
            BTreeMap::new()
        };
        for report in &result.reports {
            for entry in &report.entries {
                let accepted = entry.accepted();
                let zh = if accepted {
                    if entry.used_zh.is_empty() {
                        entry.zh.clone()
                    } else {
                        entry.used_zh.clone()
                    }
                } else {
                    String::new()
                };
                rows.insert(
                    entry.en.clone(),
                    DraftRow {
                        en: entry.en.clone(),
                        zh,
                        status: entry.status.as_str().into(),
                        reason: entry.reason.clone(),
                    },
                );
            }
        }
        for (en, reason) in &result.pending {
            let row = rows.entry(en.clone()).or_insert_with(|| DraftRow {
                en: en.clone(),
                zh: String::new(),
                status: "pending".into(),
                reason: reason.clone(),
            });
            if row.zh.is_empty() && row.status == "pending" {
                row.reason.clone_from(reason);
            }
        }
        for (en, zh) in local {
            rows.insert(
                en.clone(),
                DraftRow {
                    en,
                    zh,
                    status: "local".into(),
                    reason: "来自本地效果名表".into(),
                },
            );
        }
        let mut draft: Vec<_> = rows.into_values().collect();
        draft.sort_by_key(|row| !row.zh.is_empty());
        let acceptable = acceptable_count(&draft);
        let unfinished = draft.len() - acceptable;
        let issue = if result.blocking_status != 0 {
            result.progress.message.clone()
        } else {
            result.errors.first().cloned().unwrap_or_default()
        };
        self.summary = format!(
            "可接受 {acceptable} · 待处理 {unfinished} · 花费 ${:.4}",
            result.progress.cost_usd
        );
        if !issue.is_empty() {
            self.summary.push_str(" · ");
            self.summary.push_str(&issue);
        }
        if draft.is_empty() {
            self.summary = "勾选的插件没有待译条目".into();
        }
        self.issue = issue;
        self.draft = draft;
    }

    fn snapshot(&self) -> Value {
        let (running, mut percent, text, cost) = match &self.job {
            Some(job) => {
                let state = job.state.lock().expect("translation state");
                if state.finished {
                    let unfinished = self.draft.len() - acceptable_count(&self.draft);
                    (
                        false,
                        if unfinished == 0 {
                            100
                        } else {
                            state.progress.percent()
                        },
                        if unfinished == 0 {
                            "完成".to_owned()
                        } else {
                            "还有待处理词条".to_owned()
                        },
                        state.progress.cost_usd,
                    )
                } else {
                    (
                        true,
                        state.progress.percent(),
                        state.text.clone(),
                        state.progress.cost_usd,
                    )
                }
            }
            None => (false, 0, String::new(), 0.0),
        };
        let acceptable = acceptable_count(&self.draft);
        if !running && self.draft.is_empty() {
            percent = 0;
        }
        json!({
            "running": running,
            "progress": percent,
            "progressText": text,
            "cost": cost,
            "costText": format!("${cost:.4}"),
            "draft": self.draft,
            "draftCount": self.draft.len(),
            "draftAcceptableCount": acceptable,
            "draftSummary": self.summary,
            "draftStale": self.stale,
            "draftIssue": self.issue,
            "draftCanRetry": self.retryable_rows().next().is_some(),
        })
    }
}

fn acceptable_count(rows: &[DraftRow]) -> usize {
    rows.iter()
        .filter(|row| !row.zh.is_empty() && row.status != "conflict")
        .count()
}

fn is_observed(context: &TermContext) -> bool {
    matches!(context.kind.as_str(), "param" | "checkbox" | "enum")
}

pub(crate) fn selected_effects(
    inventory: &Inventory,
    store: &DictStore,
) -> Result<Vec<NameRow>, Error> {
    let groups: Vec<_> = inventory
        .groups
        .iter()
        .filter(|group| group.selected)
        .map(|group| group.id.clone())
        .collect();
    let rows = names::collect_rows(
        inventory,
        store.resolve(),
        &names::packaged_effect_names(store)?,
        Some(&groups),
        true,
    );
    Ok(rows
        .into_iter()
        .filter(|row| {
            !row.locked
                && !row
                    .en
                    .chars()
                    .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
                && (row.zh.is_empty() || row.zh.to_lowercase() == row.en.to_lowercase())
        })
        .collect())
}

fn continuum_translations(
    contexts: &BTreeMap<String, TermContext>,
) -> Result<BTreeMap<String, String>, Error> {
    if !contexts
        .values()
        .any(|context| context.plugin == "Continuum")
    {
        return Ok(BTreeMap::new());
    }
    let table: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../../../../data/bcc_zh.json"))?;
    let mut aliases = BTreeMap::new();
    for (en, zh) in &table {
        let normalized = en.trim().to_lowercase();
        aliases
            .entry(normalized)
            .and_modify(|alias| *alias = None)
            .or_insert(Some(zh));
    }
    let candidates: Vec<_> = contexts
        .iter()
        .filter(|(_, context)| context.plugin == "Continuum")
        .filter_map(|(en, _)| {
            let zh = table
                .get(en)
                .or_else(|| aliases.get(&en.trim().to_lowercase()).copied().flatten())?;
            Some(RawEntry::new(en, zh))
        })
        .collect();
    let report = run_gates(&candidates, None, &Glossary::new(), 0, contexts);
    Ok(report
        .accepted()
        .map(|entry| (entry.en.clone(), entry.used_zh.clone()))
        .collect())
}

#[cfg(test)]
#[test]
fn only_current_pending_draft_rows_can_be_retried() {
    let root = tempfile::tempdir().unwrap();
    let mut app = crate::Workbench::with_installs(root.path().into(), Vec::new(), false);
    app.translation.draft = [
        ("Conflict", "", "conflict"),
        ("Translated", "已翻译", "ok"),
        (" \t", "", "pending"),
        (" Pending ", "", "pending"),
    ]
    .into_iter()
    .map(|(en, zh, status)| DraftRow {
        en: en.into(),
        zh: zh.into(),
        status: status.into(),
        reason: String::new(),
    })
    .collect();

    assert_eq!(
        app.translation.retry_names(&mut app.dictionary).unwrap(),
        [" Pending "]
    );
    assert_eq!(app.translation.snapshot()["draftCanRetry"], true);

    app.translation.invalidate();
    let stale = app.handle(crate::Command::RetryTranslation).unwrap();
    assert_eq!(stale["draftCount"], 4);
    assert_eq!(stale["draftCanRetry"], false);
    assert_eq!(stale["running"], false);

    app.translation.draft.pop();
    app.translation.stale = false;
    let response: Value = serde_json::from_str(&crate::execute(
        &mut app,
        r#"{"command":"retry-translation"}"#,
    ))
    .unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["data"]["draftCount"], 3);
    assert_eq!(response["data"]["draftCanRetry"], false);
    assert_eq!(response["data"]["running"], false);
}

#[cfg(test)]
mod draft_tests {
    use aelocalizer_core::inventory::{NameOrigin, Plugin, PluginGroup};
    use aelocalizer_dictionary::DictStore;
    use aelocalizer_translation::{DraftEntry, GateReport};

    use super::*;
    use crate::{Command, Workbench};

    fn report(en: &str, zh: &str) -> GateReport {
        GateReport {
            entries: vec![DraftEntry {
                en: en.into(),
                zh: zh.into(),
                ..DraftEntry::default()
            }],
            ..GateReport::default()
        }
    }

    #[test]
    fn menu_drafts_check_the_whole_capacity_and_keep_later_scoped_translations() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(folder.path().into(), Vec::new(), false);
        let menu = |parameter: &str, options: &[&str], capacity, display_only| MenuDefinition {
            effect: "effect".into(),
            parameter: parameter.into(),
            options: options.iter().map(|en| (*en).into()).collect(),
            encoding: "utf8".into(),
            capacity,
            display_only,
        };
        app.translation.draft_menus = vec![
            menu("legacy", &["Option Alpha", "Option Bravo"], 30, false),
            menu(
                "display",
                &["Display Mode", "Output Mode", "Protected Mode"],
                20,
                true,
            ),
        ];
        app.translation.draft_contexts = [
            ("Option Alpha", "legacy"),
            ("Option Bravo", "legacy"),
            ("Display Mode", "display"),
            ("Output Mode", "display"),
            ("Protected Mode", "display"),
        ]
        .into_iter()
        .map(|(en, param)| {
            (
                en.into(),
                TermContext {
                    kind: "enum".into(),
                    effect: "effect".into(),
                    parameter: param.into(),
                    ..Default::default()
                },
            )
        })
        .collect();
        app.translation.apply_result(
            &TranslateResult {
                reports: vec![
                    report("Option Alpha", "选项甲甲甲"),
                    report("Option Bravo", "选项乙乙乙"),
                    report("Display Mode", "显示模式"),
                    report("Output Mode", "输出|模式"),
                    report("Protected Mode", "旧草稿"),
                    report("Normal Effect", "正常效果"),
                ],
                ..Default::default()
            },
            false,
            BTreeMap::new(),
        );
        let path = folder.path().join("store.json");
        let mut store = DictStore::load(&path).unwrap();
        store.set_scoped_popup_overrides(Some(
            [(
                "effect\u{1f}display\u{1f}Protected Mode".into(),
                "最新专属模式".into(),
            )]
            .into_iter()
            .collect(),
        ));
        store.save(&path).unwrap();

        let accepted = app.handle(Command::AcceptDraft).unwrap();
        assert_eq!(accepted["draftCount"], 4);
        assert!(
            accepted["draft"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["en"] == "Option Alpha" || row["en"] == "Option Bravo")
                .all(|row| row["reason"] == "下拉译名超出当前 AE 的可用容量")
        );
        let saved = DictStore::load(&path).unwrap();
        assert_eq!(saved.resolve()["Display Mode"].zh, "显示模式");
        assert_eq!(saved.resolve()["Normal Effect"].zh, "正常效果");
        assert!(!saved.resolve().contains_key("Option Alpha"));
        assert!(!saved.resolve().contains_key("Option Bravo"));
        assert!(!saved.resolve().contains_key("Output Mode"));
        assert!(!saved.resolve().contains_key("Protected Mode"));
        assert_eq!(
            saved.scoped_popup_overrides().unwrap()["effect\u{1f}display\u{1f}Protected Mode"],
            "最新专属模式"
        );
        for (key, zh) in [("Option Alpha", "选项甲"), ("Option Bravo", "选项乙")] {
            app.handle(Command::EditDraft {
                key: key.into(),
                zh: zh.into(),
            })
            .unwrap();
        }
        assert_eq!(app.handle(Command::AcceptDraft).unwrap()["draftCount"], 2);
        let saved = DictStore::load(&path).unwrap();
        assert_eq!(saved.resolve()["Option Alpha"].zh, "选项甲");
        assert_eq!(saved.resolve()["Option Bravo"].zh, "选项乙");
    }

    #[test]
    fn observed_parameter_drafts_share_acceptance_and_preserve_new_scoped_translations() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(folder.path().into(), Vec::new(), false);
        let observed = TermContext {
            kind: "param".into(),
            effect: "effect-id".into(),
            parameter: "param-id".into(),
            ..Default::default()
        };
        app.translation.draft_contexts = [
            ("Strength Value".into(), observed.clone()),
            ("Shared Switch".into(), observed),
        ]
        .into();
        app.translation.apply_result(
            &TranslateResult {
                reports: vec![
                    report("Named Effect", "原有效果名"),
                    report("Strength Value", "强度值"),
                    report("Shared Switch", "草稿开关"),
                ],
                ..Default::default()
            },
            false,
            BTreeMap::new(),
        );

        let path = folder.path().join("store.json");
        let mut store = DictStore::load(&path).unwrap();
        store.set_scoped_popup_overrides(Some(
            [(
                "another\u{1f}menu\u{1f}Shared Switch".into(),
                "专属开关".into(),
            )]
            .into_iter()
            .collect(),
        ));
        store.save(&path).unwrap();

        let result = app.handle(Command::AcceptDraft).unwrap();
        assert_eq!(result["draftCount"], 1);
        assert_eq!(result["draft"][0]["en"], "Shared Switch");
        assert_eq!(result["draft"][0]["status"], "conflict");
        let saved = DictStore::load(&path).unwrap();
        assert_eq!(saved.resolve()["Named Effect"].zh, "原有效果名");
        assert_eq!(saved.resolve()["Strength Value"].zh, "强度值");
        assert!(!saved.resolve().contains_key("Shared Switch"));
        assert_eq!(
            saved.scoped_popup_overrides().unwrap()["another\u{1f}menu\u{1f}Shared Switch"],
            "专属开关"
        );
    }

    #[test]
    fn starting_plugin_translation_combines_effect_names_parameters_and_verified_menu_options() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(folder.path().into(), Vec::new(), false);
        app.inventory = Some(Inventory {
            groups: vec![PluginGroup {
                id: "continuum".into(),
                label: "Continuum".into(),
                vendor: "Boris FX".into(),
                selected: true,
                files: vec![Plugin {
                    display_name: "BCC 3D Image Shatter".into(),
                    match_names: vec!["BCC Shatter ID".into()],
                    name_origin: NameOrigin::Pipl,
                    ..Default::default()
                }],
                channels: Default::default(),
            }],
            ..Default::default()
        });
        let observation = json!({
            "rows": [
                {"kind":"param", "effect":"BCC Shatter ID", "parameter":"pieces", "en":"Shatter Pieces", "painted":false},
                {"kind":"enum", "effect":"BCC Shatter ID", "parameter":"unverified", "en":"Unverified Mode", "painted":false},
            ],
            "popup_definitions": [
                {"effect":"BCC Shatter ID","parameter":"menu","options":["Mode Value", "未改译名"],
                 "encoding":"utf8","capacity":50,"display_only":true},
            ],
        });

        let started = app
            .start_translation_from_snapshot(Vec::new(), false, &observation)
            .unwrap();
        assert_eq!(started["draftCount"], 3);
        assert_eq!(started["draft"][0]["en"], "Mode Value");
        assert_eq!(started["draft"][0]["status"], "pending");
        assert_eq!(started["draft"][1]["en"], "Shatter Pieces");
        assert_eq!(started["draft"][2]["zh"], "BCC 3D 图像碎裂");
        assert_eq!(started["draft"][2]["status"], "local");
        assert_eq!(
            app.translation.draft_contexts["Shatter Pieces"].effect,
            "BCC Shatter ID"
        );
        assert_eq!(
            app.translation.retry_names(&mut app.dictionary).unwrap(),
            ["Mode Value", "Shatter Pieces"]
        );

        app.handle(Command::EditDraft {
            key: "Shatter Pieces".into(),
            zh: "碎片数".into(),
        })
        .unwrap();
        app.handle(Command::EditDraft {
            key: "Mode Value".into(),
            zh: "模式值".into(),
        })
        .unwrap();
        assert_eq!(app.handle(Command::AcceptDraft).unwrap()["draftCount"], 0);
        let saved = DictStore::load(&folder.path().join("store.json")).unwrap();
        assert_eq!(saved.resolve()["Shatter Pieces"].zh, "碎片数");
        assert_eq!(
            saved.resolve()["BCC 3D Image Shatter"].zh,
            "BCC 3D 图像碎裂"
        );
        assert_eq!(saved.resolve()["Mode Value"].zh, "模式值");
        assert!(!saved.resolve().contains_key("Unverified Mode"));
    }

    #[test]
    fn translation_uses_verified_continuum_names_without_a_model_connection() {
        let root = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(root.path().into(), Vec::new(), false);
        let group =
            |id: &str, label: &str, selected, candidates: &[(&str, NameOrigin)]| PluginGroup {
                id: id.into(),
                label: label.into(),
                vendor: "Boris FX".into(),
                selected,
                files: candidates
                    .iter()
                    .map(|(name, origin)| Plugin {
                        display_name: (*name).into(),
                        name_origin: *origin,
                        name_capacity: Some(name.len()),
                        ..Plugin::default()
                    })
                    .collect(),
                channels: Default::default(),
            };
        app.inventory = Some(Inventory {
            groups: vec![
                group(
                    "bcc",
                    "Continuum (4 个效果)",
                    true,
                    &[
                        ("BCC 3D Image Shatter", NameOrigin::Pipl),
                        ("BCC 3 Way Color Grade", NameOrigin::Pipl),
                        ("已经中文", NameOrigin::Pipl),
                        ("Filename only", NameOrigin::Filename),
                    ],
                ),
                group(
                    "sapphire",
                    "Sapphire",
                    true,
                    &[("S_Glow", NameOrigin::Pipl)],
                ),
                group(
                    "other",
                    "Other",
                    false,
                    &[("Unselected effect", NameOrigin::Pipl)],
                ),
            ],
            ..Inventory::default()
        });
        app.handle(Command::SaveWord {
            key: " bcc 3 way color grade ".into(),
            zh: "已锁定词".into(),
        })
        .unwrap();
        let draft = app
            .handle(Command::Translate { names: Vec::new() })
            .unwrap();
        assert_eq!(draft["draftCount"], 1);
        assert_eq!(draft["draftAcceptableCount"], 1);
        assert_eq!(draft["progress"], 100);
        assert_eq!(draft["cost"], 0.0);
        assert_eq!(draft["draft"][0]["en"], "BCC 3D Image Shatter");
        assert_eq!(draft["draft"][0]["zh"], "BCC 3D 图像碎裂");
        assert_eq!(draft["draft"][0]["status"], "local");
    }

    #[test]
    fn retry_skips_resolved_pending_rows_and_preserves_successful_drafts() {
        let root = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(root.path().into(), Vec::new(), false);
        app.translation.draft_base = ["Kept effect", "Retry effect", "Already resolved"]
            .into_iter()
            .map(|key| (key.into(), None))
            .collect();
        app.translation.apply_result(
            &TranslateResult {
                reports: vec![report("Kept effect", "原译名")],
                pending: [
                    ("Retry effect".into(), "暂未返回".into()),
                    ("Already resolved".into(), "暂未返回".into()),
                ]
                .into(),
                ..TranslateResult::default()
            },
            false,
            BTreeMap::new(),
        );
        app.handle(Command::EditDraft {
            key: "Kept effect".into(),
            zh: "手工校订".into(),
        })
        .unwrap();
        app.handle(Command::SaveWord {
            key: "Already resolved".into(),
            zh: "后续新词".into(),
        })
        .unwrap();
        assert_eq!(
            app.translation.retry_names(&mut app.dictionary).unwrap(),
            ["Retry effect"]
        );
        app.translation.job = Some(Running {
            token: CancellationToken::default(),
            retry: true,
            local: BTreeMap::new(),
            state: Arc::new(Mutex::new(JobState {
                finished: true,
                result: Some(Box::new(TranslateResult {
                    reports: vec![report("Retry effect", "重试译名")],
                    ..TranslateResult::default()
                })),
                ..JobState::default()
            })),
        });
        let polled = app.handle(Command::PollTranslation).unwrap();
        assert_eq!(polled["draftCount"], 2);
        assert_eq!(polled["draftAcceptableCount"], 2);
        assert_eq!(polled["draft"][0]["en"], "Kept effect");
        assert_eq!(polled["draft"][0]["zh"], "手工校订");
        assert_eq!(polled["draft"][1]["en"], "Retry effect");
        assert_eq!(polled["draft"][1]["zh"], "重试译名");
    }

    #[test]
    fn accept_preserves_newer_aliased_word_until_the_conflict_is_edited() {
        let root = tempfile::tempdir().unwrap();
        let mut app = Workbench::with_installs(root.path().into(), Vec::new(), false);
        app.handle(Command::SaveWord {
            key: "Glow Effect".into(),
            zh: "初始词".into(),
        })
        .unwrap();
        let resolved = app.dictionary.reload().unwrap().resolve();
        let lookup = Lookup::new(resolved);
        app.translation.draft_base = [
            ("glow effect".into(), lookup.get("glow effect").cloned()),
            ("Independent".into(), None),
        ]
        .into();
        app.translation.apply_result(
            &TranslateResult {
                reports: vec![
                    report("glow effect", "草稿词"),
                    report("Independent", "独立新词"),
                ],
                ..TranslateResult::default()
            },
            false,
            BTreeMap::new(),
        );

        let path = root.path().join("store.json");
        let mut newer = DictStore::load(&path).unwrap();
        newer.upsert_user("Glow Effect", "后续词", Some(true));
        newer.save(&path).unwrap();

        let accepted = app.handle(Command::AcceptDraft).unwrap();
        assert_eq!(accepted["draftAcceptableCount"], 0);
        assert_eq!(accepted["draftCount"], 1);
        assert_eq!(accepted["draft"][0]["status"], "conflict");
        let current = DictStore::load(&path).unwrap();
        assert_eq!(current.resolve()["Glow Effect"].zh, "后续词");
        assert_eq!(current.resolve()["Independent"].zh, "独立新词");
        assert!(!current.resolve().contains_key("glow effect"));

        app.handle(Command::EditDraft {
            key: "glow effect".into(),
            zh: "人工合并".into(),
        })
        .unwrap();
        assert_eq!(app.handle(Command::AcceptDraft).unwrap()["draftCount"], 0);
        let updated = DictStore::load(&path).unwrap();
        assert_eq!(updated.resolve()["Glow Effect"].zh, "人工合并");
        assert!(updated.resolve()["Glow Effect"].locked);
        assert!(!updated.resolve().contains_key("glow effect"));
    }
}

fn stub_enabled() -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var_os("AELOC_TRANSLATE_STUB").is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

pub(crate) fn make_translator(config: AiConfig) -> Result<Translator, Error> {
    #[cfg(debug_assertions)]
    if stub_enabled() {
        return Ok(Translator::with_transport(config, Arc::new(StubTransport)));
    }
    Ok(Translator::new(config)?)
}

/// Debug-only transport used by offscreen UI probes; never reachable in release builds.
#[cfg(debug_assertions)]
struct StubTransport;

#[cfg(debug_assertions)]
impl aelocalizer_translation::Transport for StubTransport {
    fn post(
        &self,
        request: &aelocalizer_translation::HttpRequest,
    ) -> Result<aelocalizer_translation::HttpResponse, aelocalizer_translation::TransportError>
    {
        let content = request
            .body
            .get("messages")
            .and_then(|messages| messages.get(3))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let names: Vec<String> = serde_json::from_str::<Value>(content)
            .ok()
            .and_then(|value| value.get("items").and_then(Value::as_array).cloned())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("en").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(delay) = std::env::var("AELOC_TRANSLATE_STUB_DELAY_MS")
            .ok()
            .and_then(|millis| millis.parse::<u64>().ok())
        {
            thread::sleep(std::time::Duration::from_millis(delay));
        }
        let rows: Vec<Value> = names
            .iter()
            .enumerate()
            .map(|(index, en)| json!({ "en": en, "zh": format!("测试译名{}", index + 1) }))
            .collect();
        let reply = json!({
            "id": "aeloc-stub",
            "object": "chat.completion",
            "model": "aeloc-stub",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": serde_json::to_string(&rows).unwrap_or_default()
                },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 16, "completion_tokens": 16, "total_tokens": 32 }
        });
        Ok(aelocalizer_translation::HttpResponse {
            status: 200,
            body: serde_json::to_vec(&reply).unwrap_or_default(),
        })
    }
}
