use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{
    AiConfig, AiError, Cache, ChatClient, ChatResult, DraftEntry, GateReport, Glossary, Message,
    RawEntry, TermContexts, Transport, World, build_messages, gates_from_text, glossary_version,
    run_gates,
};

const CANCELLED: &str = "用户已取消翻译。";

pub fn estimate_cost(model: &str, prompt_tokens: u64, completion_tokens: u64) -> f64 {
    let (input, output) = match model {
        "deepseek-chat" => (0.14, 0.28),
        "deepseek-reasoner" => (0.55, 2.19),
        "gpt-4o-mini" => (0.15, 0.60),
        "gpt-4o" => (2.50, 10.00),
        "qwen-plus" => (0.11, 0.28),
        "glm-4-flash" => (0.014, 0.014),
        "moonshot-v1-8k" => (1.68, 1.68),
        _ => (0.50, 1.50),
    };
    (prompt_tokens as f64 * input + completion_tokens as f64 * output) / 1_000_000.0
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TranslateRequest {
    pub names: Vec<String>,
    pub plugin: String,
    pub effect: String,
    pub contexts: TermContexts,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub accepted: usize,
    pub rejected: usize,
    pub shortened: usize,
    pub untranslated: usize,
    pub cost_usd: f64,
    pub elapsed: f64,
    pub current_batch: usize,
    pub total_batches: usize,
    pub message: String,
}

impl Progress {
    pub fn percent(&self) -> usize {
        self.done
            .saturating_mul(100)
            .checked_div(self.total)
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct TranslateResult {
    pub reports: Vec<GateReport>,
    pub progress: Progress,
    pub cache_hits: usize,
    pub errors: Vec<String>,
    pub pending: BTreeMap<String, String>,
    pub blocking_status: u16,
}

impl TranslateResult {
    pub fn service_confirmed(&self) -> bool {
        self.blocking_status == 0
            && self.errors.is_empty()
            && self.pending.is_empty()
            && self.progress.done > self.cache_hits
    }

    pub fn accepted_entries(&self) -> Vec<&DraftEntry> {
        self.reports.iter().flat_map(GateReport::accepted).collect()
    }

    fn record(&mut self, report: GateReport) {
        if report.entries.is_empty() {
            return;
        }
        self.progress.done += report.entries.len();
        self.progress.accepted += report.accepted().count();
        self.progress.rejected += report.rejected;
        self.progress.shortened += report.shortened;
        self.progress.untranslated += report.untranslated;
        self.reports.push(report);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InterruptKind {
    BudgetExceeded,
    Cancelled,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq)]
#[error("{}", result.progress.message)]
pub struct TranslateInterrupted {
    pub kind: InterruptKind,
    pub result: Box<TranslateResult>,
}

#[derive(Clone, Default, Debug)]
pub struct CancellationToken(Arc<(Mutex<bool>, Condvar)>);

impl CancellationToken {
    pub fn cancel(&self) {
        let (cancelled, changed) = self.0.as_ref();
        *cancelled.lock().expect("cancellation lock") = true;
        changed.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.0.lock().expect("cancellation lock")
    }

    fn wait(&self, duration: Duration) -> bool {
        let (cancelled, changed) = self.0.as_ref();
        let (result, _) = changed
            .wait_timeout_while(
                cancelled.lock().expect("cancellation lock"),
                duration,
                |cancelled| !*cancelled,
            )
            .expect("cancellation wait");
        *result
    }
}

struct Batch {
    names: Vec<String>,
    retry: bool,
}

enum ServiceFailure {
    Cancelled,
    Error(AiError),
}

pub struct Translator {
    config: AiConfig,
    client: ChatClient,
    pub cache: Cache,
    pub glossary: Glossary,
    pub world: Option<World>,
    cancellation: CancellationToken,
}

impl Translator {
    pub fn new(config: AiConfig) -> Result<Self, AiError> {
        let client = ChatClient::new(config.clone())?;
        Ok(Self::with_client(config, client))
    }

    pub fn with_transport(config: AiConfig, transport: Arc<dyn Transport>) -> Self {
        let client = ChatClient::with_transport(config.clone(), transport);
        Self::with_client(config, client)
    }

    pub fn with_client(config: AiConfig, client: ChatClient) -> Self {
        Self {
            config: config.resolved(),
            client,
            cache: Cache::default(),
            glossary: Glossary::new(),
            world: None,
            cancellation: CancellationToken::default(),
        }
    }

    pub fn config(&self) -> &AiConfig {
        &self.config
    }

    pub fn set_budget_usd(&mut self, budget_usd: f64) {
        self.config.budget_usd = budget_usd;
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn translate(
        &self,
        request: TranslateRequest,
        mut on_progress: impl FnMut(&Progress),
    ) -> Result<TranslateResult, TranslateInterrupted> {
        let TranslateRequest {
            names,
            plugin,
            effect,
            contexts,
        } = request;
        let mut seen = HashSet::new();
        let names = names
            .into_iter()
            .filter(|name| !name.is_empty() && seen.insert(name.clone()))
            .collect::<Vec<_>>();
        let mut job = Job {
            translator: self,
            started: Instant::now(),
            names: &names,
            on_progress: &mut on_progress,
            result: TranslateResult {
                progress: Progress {
                    total: names.len(),
                    ..Progress::default()
                },
                ..TranslateResult::default()
            },
        };
        let mut cache_keys = BTreeMap::new();
        let mut cached_names = HashSet::new();
        if self.config.use_cache {
            let version = glossary_version(&self.glossary);
            let mut cached = Vec::new();
            for name in &names {
                let key = Cache::key(
                    name,
                    &plugin,
                    &version,
                    &self.config.model,
                    &effect,
                    contexts.get(name),
                );
                if let Some(translation) = self.cache.get(&key) {
                    cached.push(RawEntry::new(name, translation));
                }
                cache_keys.insert(name.clone(), key);
            }
            let mut report = run_gates(&cached, self.world, &self.glossary, 0, &contexts);
            report.entries.retain(|entry| {
                if entry.accepted() {
                    cached_names.insert(entry.en.clone());
                    true
                } else {
                    self.cache.pop(&cache_keys[&entry.en]);
                    false
                }
            });
            report.total = report.entries.len();
            report.rejected = 0;
            report.untranslated = 0;
            job.result.cache_hits = report.total;
            job.result.record(report);
        }
        job.report_progress();
        let pending = names
            .iter()
            .filter(|name| !cached_names.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(job.finish("全部命中缓存"));
        }

        let batch_size = self.config.batch_size.max(1) as usize;
        let mut batches = pending
            .chunks(batch_size)
            .map(|names| Batch {
                names: names.to_vec(),
                retry: false,
            })
            .collect::<VecDeque<_>>();
        job.result.progress.total_batches = batches.len();
        while let Some(batch) = batches.pop_front() {
            job.result.progress.current_batch += 1;
            let batch_no = job.result.progress.current_batch;
            let original_width = batch.names.len();
            let mut missing = batch.names;
            let mut reason = "";
            let mut server_error = None;
            let mut repair = Vec::new();
            for attempt in usize::from(batch.retry)..2 {
                if self.cancellation.is_cancelled() {
                    return Err(job.interrupt(InterruptKind::Cancelled, CANCELLED.into()));
                }
                if job.result.progress.cost_usd >= self.config.budget_usd {
                    return Err(job.budget_exceeded(false));
                }
                let action = if attempt == 0 {
                    "正在翻译"
                } else {
                    "正在补译本批漏项"
                };
                job.result.progress.message = format!(
                    "{action}第 {batch_no}/{} 批（{} 条）",
                    job.result.progress.total_batches,
                    missing.len()
                );
                job.report_progress();

                let mut request_contexts = TermContexts::new();
                for name in &missing {
                    if let Some(context) = contexts.get(name) {
                        let mut context = context.clone();
                        if repair.contains(name) {
                            context.repair_short = Some(true);
                        }
                        request_contexts.insert(name.clone(), context);
                    }
                }
                let messages = build_messages(
                    &missing,
                    &plugin,
                    &effect,
                    &request_contexts,
                    &self.glossary,
                );
                let response = match self.call_with_retry(&messages) {
                    Ok(response) => response,
                    Err(ServiceFailure::Cancelled) => {
                        return Err(job.interrupt(InterruptKind::Cancelled, CANCELLED.into()));
                    }
                    Err(ServiceFailure::Error(error)) => {
                        server_error = Some(error);
                        break;
                    }
                };
                job.result.progress.cost_usd += estimate_cost(
                    &self.config.model,
                    response.usage.prompt_tokens,
                    response.usage.completion_tokens,
                );
                let mut report = gates_from_text(
                    &response.text,
                    self.world,
                    &self.glossary,
                    0,
                    Some(&missing),
                    &contexts,
                );
                repair.clear();
                if attempt == 0 {
                    report.entries.retain(|entry| {
                        let can_repair = entry.reason.starts_with("译文过短")
                            && contexts.get(&entry.en).is_some_and(|context| {
                                matches!(context.kind.as_str(), "param" | "checkbox" | "enum")
                                    && !context.effect.is_empty()
                                    && !context.parameter.is_empty()
                            });
                        if can_repair {
                            repair.push(entry.en.clone());
                        }
                        !can_repair
                    });
                    report.rejected -= repair.len();
                    report.total -= repair.len();
                }
                for entry in report.accepted() {
                    if let Some(key) = cache_keys.get(&entry.en) {
                        self.cache.put(key.clone(), entry.zh.clone());
                    }
                }
                let returned = report
                    .entries
                    .iter()
                    .map(|entry| entry.en.as_str())
                    .collect::<HashSet<_>>();
                missing.retain(|name| !returned.contains(name.as_str()));
                reason = if !report.parse_error.is_empty() {
                    "翻译服务返回的译文格式不正确。"
                } else if !repair.is_empty() {
                    "部分译文过短，未取得完整译名。"
                } else {
                    "翻译服务遗漏、重复或改写了原文。"
                };
                job.result.record(report);

                if job.result.progress.cost_usd > self.config.budget_usd {
                    return Err(job.budget_exceeded(true));
                }
                if self.cancellation.is_cancelled() {
                    return Err(job.interrupt(InterruptKind::Cancelled, CANCELLED.into()));
                }
                if missing.is_empty() {
                    break;
                }
                if response.finish_reason == "length" {
                    reason = "翻译服务的输出达到上限。";
                    if attempt == 0 && original_width > 1 {
                        let width = original_width.div_ceil(2);
                        batches.push_front(Batch {
                            names: std::mem::take(&mut missing),
                            retry: true,
                        });
                        batches = batches
                            .into_iter()
                            .flat_map(|batch| {
                                batch
                                    .names
                                    .chunks(width)
                                    .map(|names| Batch {
                                        names: names.to_vec(),
                                        retry: batch.retry,
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .collect();
                        job.result.progress.total_batches = batch_no + batches.len();
                        break;
                    }
                }
            }

            let visible_error = server_error
                .as_ref()
                .map(|error| redact(&error.to_string(), &self.config.api_key));
            let reason = visible_error.as_deref().unwrap_or(reason);
            if !missing.is_empty() {
                job.result.errors.push(format!(
                    "第 {batch_no} 批有 {} 条待处理。{reason}",
                    missing.len()
                ));
                for name in missing {
                    job.result.pending.insert(name, reason.into());
                }
            }
            if let Some(error) =
                server_error.filter(|error| matches!(error.status, 401 | 402 | 403 | 404 | 429))
            {
                job.result.blocking_status = error.status;
                for batch in batches {
                    let prefix = if batch.retry {
                        "尚未重试。"
                    } else {
                        "尚未发送。"
                    };
                    for name in batch.names {
                        job.result.pending.insert(name, format!("{prefix}{reason}"));
                    }
                }
                return Ok(job.finish(reason));
            }
            job.report_progress();
        }
        let message = if job.result.pending.is_empty() {
            "完成"
        } else {
            "部分词条待处理"
        };
        Ok(job.finish(message))
    }

    fn call_with_retry(&self, messages: &[Message]) -> Result<ChatResult, ServiceFailure> {
        for attempt in 0..3 {
            if self.cancellation.is_cancelled() {
                return Err(ServiceFailure::Cancelled);
            }
            match self.client.chat(messages, 2048) {
                Ok(response) => return Ok(response),
                Err(error) if !error.retryable || attempt == 2 => {
                    return Err(ServiceFailure::Error(error));
                }
                Err(_) if self.cancellation.wait(Duration::from_secs(1 << attempt)) => {
                    return Err(ServiceFailure::Cancelled);
                }
                Err(_) => {}
            }
        }
        unreachable!("the final request always returns")
    }
}

fn redact(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        message.into()
    } else {
        message.replace(secret, "***")
    }
}

struct Job<'a, F> {
    translator: &'a Translator,
    started: Instant,
    names: &'a [String],
    on_progress: &'a mut F,
    result: TranslateResult,
}

impl<F: FnMut(&Progress)> Job<'_, F> {
    fn report_progress(&mut self) {
        (self.on_progress)(&self.result.progress);
    }

    fn finish(mut self, message: &str) -> TranslateResult {
        if self.translator.config.use_cache && self.translator.cache.flush().is_err() {
            self.result.errors.push("本次译文缓存暂时无法保存。".into());
        }
        self.result.progress.elapsed = self.started.elapsed().as_secs_f64();
        self.result.progress.message = message.into();
        self.report_progress();
        self.result
    }

    fn interrupt(mut self, kind: InterruptKind, message: String) -> TranslateInterrupted {
        let reviewed = self
            .result
            .reports
            .iter()
            .flat_map(|report| &report.entries)
            .map(|entry| entry.en.as_str())
            .collect::<HashSet<_>>();
        for name in self.names {
            if !reviewed.contains(name.as_str()) {
                self.result
                    .pending
                    .entry(name.clone())
                    .or_insert_with(|| message.clone());
            }
        }
        self.result.errors.push(message.clone());
        TranslateInterrupted {
            kind,
            result: Box::new(self.finish(&message)),
        }
    }

    fn budget_exceeded(self, overspent: bool) -> TranslateInterrupted {
        let comparison = if overspent { "超过" } else { "达到" };
        let message = format!(
            "已估算花费 ${:.4}，{comparison}预算上限 ${:.2}。",
            self.result.progress.cost_usd, self.translator.config.budget_usd
        );
        self.interrupt(InterruptKind::BudgetExceeded, message)
    }
}
