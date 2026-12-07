use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::prompt::python_json;
use crate::{AiConfig, ChatClient, Message, PANEL_SYSTEM_PROMPT, estimate_cost, strip_code_fence};

static PLACEHOLDERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{[^{}\r\n]+\}|\{[A-Za-z_][\w.:-]*\}|%(?:\d+\$)?[sdif]|%\d+|\\[nrt]").unwrap()
});
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r\n|\r|\n|\t").unwrap());

pub fn validate_panel_label(source: &str, translation: &str) -> Result<(), &'static str> {
    if translation.trim().is_empty()
        || translation.chars().count() > 12_000
        || translation.contains('\0')
    {
        return Err("界面译文为空、过长或含非法字符");
    }
    let match_tokens = |text: &str| {
        let mut tokens = PLACEHOLDERS
            .find_iter(text)
            .map(|item| item.as_str().to_owned())
            .collect::<Vec<_>>();
        tokens.sort_unstable();
        tokens
    };
    if match_tokens(source) != match_tokens(translation) {
        return Err("译文占位符或转义不一致");
    }
    if WHITESPACE
        .find_iter(source)
        .map(|item| item.as_str())
        .ne(WHITESPACE.find_iter(translation).map(|item| item.as_str()))
    {
        return Err("译文换行或制表符不一致");
    }
    Ok(())
}

pub fn translate_panel_labels(
    config: &AiConfig,
    panel: &str,
    labels: &[String],
) -> (BTreeMap<String, String>, String) {
    let client = ChatClient::new(config.clone());
    match client {
        Ok(mut client) => {
            client.timeout = Duration::from_secs(25);
            translate_panel_labels_with_client(config, &client, panel, labels)
        }
        Err(error) => (BTreeMap::new(), error.to_string()),
    }
}

pub fn translate_panel_labels_with_client(
    config: &AiConfig,
    client: &ChatClient,
    panel: &str,
    labels: &[String],
) -> (BTreeMap<String, String>, String) {
    let mut translated = BTreeMap::new();
    let mut spent = 0.0;
    let config = config.resolved();
    for batch in labels.chunks(config.batch_size.clamp(1, 20) as usize) {
        let items = serde_json::Map::from_iter(
            batch
                .iter()
                .enumerate()
                .map(|(index, label)| (index.to_string(), json!(label))),
        );
        let content = python_json(&json!({"panel": panel, "labels": items}));
        let input = content.chars().count();
        let limit = input.clamp(512, 4096) as u32;
        let allowance = estimate_cost(
            &config.model,
            (input + PANEL_SYSTEM_PROMPT.chars().count()) as u64,
            limit.into(),
        );
        if spent + allowance > config.budget_usd {
            return (translated, "已达到 AI 翻译预算".into());
        }
        let answer = match client.chat(
            &[
                Message::new("system", PANEL_SYSTEM_PROMPT),
                Message::new("user", content),
            ],
            limit,
        ) {
            Ok(answer) => answer,
            Err(error) => return (translated, error.to_string()),
        };
        spent += estimate_cost(
            &config.model,
            answer.usage.prompt_tokens,
            answer.usage.completion_tokens,
        );
        let Ok(Value::Object(values)) =
            serde_json::from_str::<Value>(&strip_code_fence(&answer.text))
        else {
            return (translated, "译文格式无效".into());
        };
        for (index, source) in batch.iter().enumerate() {
            if let Some(translation) = values
                .get(&index.to_string())
                .and_then(Value::as_str)
                .filter(|translation| validate_panel_label(source, translation).is_ok())
            {
                translated.insert(source.clone(), translation.into());
            }
        }
    }
    (translated, String::new())
}
