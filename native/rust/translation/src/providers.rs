use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt;

pub const DEFAULT_PROVIDER: &str = "deepseek";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct ProviderPreset {
    pub key: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub models: &'static [&'static str],
    pub needs_key: bool,
    pub note: &'static str,
}

const fn preset(
    key: &'static str,
    label: &'static str,
    base_url: &'static str,
    default_model: &'static str,
    models: &'static [&'static str],
    needs_key: bool,
    note: &'static str,
) -> ProviderPreset {
    ProviderPreset {
        key,
        label,
        base_url,
        default_model,
        models,
        needs_key,
        note,
    }
}

pub fn provider_presets() -> &'static [ProviderPreset] {
    const PRESETS: &[ProviderPreset] = &[
        preset(
            "deepseek",
            "DeepSeek（默认）",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
            &["deepseek-chat", "deepseek-reasoner"],
            true,
            "中文术语表现好、价格低，适合批量生成词典",
        ),
        preset(
            "openai",
            "OpenAI",
            "https://api.openai.com/v1",
            "gpt-4o-mini",
            &["gpt-4o-mini", "gpt-4o", "gpt-4.1-mini"],
            true,
            "",
        ),
        preset(
            "claude",
            "Claude（OpenAI 兼容层）",
            "https://api.anthropic.com/v1",
            "claude-3-5-sonnet-latest",
            &["claude-3-5-sonnet-latest", "claude-3-5-haiku-latest"],
            true,
            "",
        ),
        preset(
            "gemini",
            "Gemini",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.0-flash",
            &["gemini-2.0-flash", "gemini-1.5-pro"],
            true,
            "",
        ),
        preset(
            "qwen",
            "通义千问",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "qwen-plus",
            &["qwen-plus", "qwen-max", "qwen-turbo"],
            true,
            "",
        ),
        preset(
            "zhipu",
            "智谱 GLM",
            "https://open.bigmodel.cn/api/paas/v4",
            "glm-4-flash",
            &["glm-4-flash", "glm-4-plus"],
            true,
            "",
        ),
        preset(
            "kimi",
            "Kimi",
            "https://api.moonshot.cn/v1",
            "moonshot-v1-8k",
            &["moonshot-v1-8k", "moonshot-v1-32k"],
            true,
            "",
        ),
        preset(
            "siliconflow",
            "硅基流动",
            "https://api.siliconflow.cn/v1",
            "Qwen/Qwen2.5-7B-Instruct",
            &["Qwen/Qwen2.5-7B-Instruct", "deepseek-ai/DeepSeek-V3"],
            true,
            "",
        ),
        preset(
            "ollama",
            "Ollama（本地，零成本零外发）",
            "http://127.0.0.1:11434/v1",
            "qwen2.5:7b",
            &["qwen2.5:7b", "qwen2.5:14b", "llama3.1:8b"],
            false,
            "完全离线；速度取决于本机显卡",
        ),
        preset(
            "custom",
            "自定义（OpenAI 兼容）",
            "",
            "",
            &[],
            true,
            "自建 vLLM / LM Studio / 公司内网",
        ),
    ];
    PRESETS
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct AiConfig {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    #[serde(skip)]
    pub api_key: String,
    pub temperature: f64,
    pub batch_size: i32,
    pub concurrency: i32,
    pub budget_usd: f64,
    pub use_cache: bool,
    pub remember_key: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            provider: DEFAULT_PROVIDER.into(),
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            temperature: 0.1,
            batch_size: 25,
            concurrency: 3,
            budget_usd: 0.50,
            use_cache: true,
            remember_key: false,
        }
    }
}

impl fmt::Debug for AiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("batch_size", &self.batch_size)
            .field("concurrency", &self.concurrency)
            .field("budget_usd", &self.budget_usd)
            .field("use_cache", &self.use_cache)
            .field("remember_key", &self.remember_key)
            .finish_non_exhaustive()
    }
}

impl AiConfig {
    fn preset(&self) -> Option<&'static ProviderPreset> {
        provider_presets()
            .iter()
            .find(|preset| preset.key == self.provider)
    }

    pub fn resolved(&self) -> Self {
        let mut config = self.clone();
        if let Some(preset) = self.preset() {
            if config.base_url.is_empty() {
                config.base_url = preset.base_url.into();
            }
            if config.model.is_empty() {
                config.model = preset.default_model.into();
            }
        }
        config
    }

    pub fn validate(&self) -> Vec<&'static str> {
        let c = self.resolved();
        let mut problems = Vec::new();
        if c.base_url.is_empty() {
            problems.push("未填写 Base URL");
        } else if !c.base_url.starts_with("http://") && !c.base_url.starts_with("https://") {
            problems.push("Base URL 必须以 http:// 或 https:// 开头");
        }
        if c.model.is_empty() {
            problems.push("未选择模型");
        }
        if c.api_key.is_empty() && c.preset().is_none_or(|preset| preset.needs_key) {
            problems.push("未填写 API Key");
        }
        if !(1..=200).contains(&c.batch_size) {
            problems.push("批量大小需在 1–200 之间");
        }
        if !(1..=8).contains(&c.concurrency) {
            problems.push("并发需在 1–8 之间");
        }
        problems
    }

    pub fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.resolved().base_url.trim_end_matches('/')
        )
    }

    pub fn from_workbench_settings(settings: &Map<String, Value>, api_key: String) -> Self {
        let mut config = Self {
            api_key,
            ..Self::default()
        };
        if let Some(provider) = settings
            .get("ai_provider")
            .and_then(Value::as_str)
            .filter(|key| provider_presets().iter().any(|preset| preset.key == *key))
        {
            config.provider = provider.into();
        }
        config.base_url = settings
            .get("ai_base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into();
        config.model = settings
            .get("ai_model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into();
        if let Some(budget) = settings
            .get("ai_budget")
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            })
            .filter(|value| *value != 0.0 && value.is_finite())
        {
            config.budget_usd = budget;
        }
        if let Some(batch) = settings
            .get("ai_batch")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            })
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| *value != 0)
        {
            config.batch_size = batch;
        }
        config
    }

    /// Supplies the translation fields for an atomic merge into settings.json.
    pub fn workbench_settings(&self) -> Map<String, Value> {
        Map::from_iter([
            ("ai_provider".into(), json!(self.provider)),
            ("ai_base_url".into(), json!(self.base_url)),
            ("ai_model".into(), json!(self.model)),
            ("ai_budget".into(), json!(self.budget_usd)),
            ("ai_batch".into(), json!(self.batch_size)),
        ])
    }
}

pub fn mask_key(key: &str) -> String {
    let count = key.chars().count();
    if count <= 8 {
        return "•".repeat(count);
    }
    let visible = key.chars().skip(count - 4).collect::<String>();
    format!("{}{}", "•".repeat(count - 4), visible)
}
