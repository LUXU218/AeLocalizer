use std::rc::Rc;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{TranslationDraft, TranslationProvider, TranslationState, Workbench, rpc::Rpc};

const SETTINGS: &str = "translation/settings";
const FORM: &str = "translation/form";
const FINISH_FORM: &str = "translation/finish-form";
const CONNECTION: &str = "translation/connection";
const DRAFT: &str = "translation/draft";
const KEY: &str = "translation/key/";

pub(crate) fn bind(ui: &Workbench, rpc: &Rpc) {
    let state = ui.global::<TranslationState>();
    state.set_draft(ModelRc::from(Rc::new(
        VecModel::<TranslationDraft>::default(),
    )));
    let weak = ui.as_weak();
    let channel = rpc.clone();
    state.on_choose_provider(move |index| {
        if let Some(ui) = weak.upgrade() {
            let state = ui.global::<TranslationState>();
            if index != state.get_provider_index()
                && let Some(provider) = state.get_providers().row_data(index as usize)
            {
                state.set_provider_index(index);
                state.set_provider_caption(provider.label.trim_end_matches("（默认）").into());
                state.set_endpoint(provider.base_url);
                state.set_model_name(provider.model);
                perform(&ui, &channel, "save-form");
            }
        }
    });

    let weak = ui.as_weak();
    let channel = rpc.clone();
    state.on_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            perform(&ui, &channel, action.as_str());
        }
    });

    let channel = rpc.clone();
    state.on_edit_draft(move |source, target| {
        channel.send(
            DRAFT,
            json!({
                "command": "edit-draft", "key": source.as_str(), "zh": target.as_str()
            }),
        );
    });
}

pub(crate) fn refresh(ui: &Workbench, rpc: &Rpc) {
    rpc.send(SETTINGS, json!({"command":"translation-settings"}));
    poll_draft(rpc);
    if ui.global::<TranslationState>().get_checking() {
        rpc.send(
            CONNECTION,
            json!({"command":"translation-connection-state"}),
        );
    }
}

pub(crate) fn poll_draft(rpc: &Rpc) {
    rpc.send(DRAFT, json!({"command":"poll-translation"}));
}

fn perform(ui: &Workbench, rpc: &Rpc, action: &str) {
    let state = ui.global::<TranslationState>();
    if action == "poll" {
        if state.get_running() {
            poll_draft(rpc);
        }
        if state.get_checking() {
            rpc.send(
                CONNECTION,
                json!({"command":"translation-connection-state"}),
            );
        }
        return;
    }
    state.set_form_error(Default::default());
    match action {
        "save-form" => save_settings(&state, rpc, FORM, None),
        "finish-form" => save_settings(&state, rpc, FINISH_FORM, None),
        "save-key" | "clear-key" | "save-and-test" => {
            let secret = state.get_secret();
            let key = match action {
                "clear-key" => Some(""),
                _ => Some(secret.trim()).filter(|value| !value.is_empty()),
            };
            if action != "save-key" || key.is_some() {
                save_settings(&state, rpc, &format!("{KEY}{action}"), key);
            }
        }
        "restore-key" => {
            rpc.send(SETTINGS, json!({"command":"restore-translation-key"}));
        }
        "translate-plugins" | "translate-selected" | "retry" => {
            let secret = state.get_secret();
            if secret.trim().is_empty() {
                start(rpc, &state, action);
            } else {
                save_settings(&state, rpc, &format!("{KEY}{action}"), Some(secret.trim()));
            }
        }
        "cancel-translation" | "accept-draft" | "discard-draft" => {
            rpc.send(DRAFT, json!({"command":action}));
        }
        _ => {}
    }
}

fn start(rpc: &Rpc, state: &TranslationState, action: &str) {
    if action == "retry" {
        rpc.send(DRAFT, json!({"command":"retry-translation"}));
        return;
    }
    let names: Vec<_> = if action == "translate-selected" {
        let selected: Vec<_> = state
            .get_selected_names()
            .iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| name.to_string())
            .collect();
        if selected.is_empty() {
            return;
        }
        selected
    } else {
        Vec::new()
    };
    rpc.send(DRAFT, json!({"command":"translate","names":names}));
}

fn save_settings(state: &TranslationState, rpc: &Rpc, tag: &str, key: Option<&str>) {
    match settings_request(state, key) {
        Ok(request) => {
            if rpc.send(tag, request) {
                if tag.starts_with(KEY) {
                    state.set_saving_key(true);
                }
                if tag == FINISH_FORM {
                    state.set_finishing_form(true);
                }
            }
        }
        Err(error) => state.set_form_error(error.into()),
    }
}

fn settings_request(state: &TranslationState, key: Option<&str>) -> Result<Value, &'static str> {
    let index = usize::try_from(state.get_provider_index()).ok();
    let provider = index
        .and_then(|index| state.get_providers().row_data(index))
        .ok_or("请选择服务商")?;
    let budget = state
        .get_budget()
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|amount| amount.is_finite() && *amount >= 0.0)
        .ok_or("预算应为非负数字")?;
    let temperature = state
        .get_temperature()
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| (0.0..=2.0).contains(value))
        .ok_or("温度应为 0 到 2 之间的数字")?;
    let batch = state
        .get_batch_size()
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|value| (1..=200).contains(value))
        .ok_or("每批条数应在 1–200 之间")?;
    let concurrency = state
        .get_concurrency()
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|value| (1..=8).contains(value))
        .ok_or("并发应在 1–8 之间")?;
    Ok(json!({
        "command": "save-translation-settings",
        "key": key,
        "config": {
            "provider": provider.key.as_str(), "base_url": state.get_endpoint().trim(),
            "model": state.get_model_name().trim(), "batch_size": batch, "concurrency": concurrency,
            "budget_usd": budget, "temperature": temperature, "use_cache": state.get_cache_enabled(),
        }
    }))
}

fn text(value: &Value) -> SharedString {
    value.as_str().unwrap_or_default().into()
}

fn numeric_text(value: &Value) -> SharedString {
    value
        .as_number()
        .map(|number| number.to_string())
        .unwrap_or_default()
        .into()
}

pub(crate) fn reply(ui: &Workbench, rpc: &Rpc, tag: &str, data: Value) {
    let state = ui.global::<TranslationState>();
    if let Some(action) = tag.strip_prefix(KEY) {
        state.set_saving_key(false);
        if data["saved"] == false {
            state.set_form_error("无法保存翻译设置".into());
            return;
        }
        update_key(&state, &data);
        if action != "clear-key" {
            state.set_secret(Default::default());
        }
        match action {
            "save-and-test" => {
                state.set_checking(true);
                rpc.send(CONNECTION, json!({"command":"test-translation-connection"}));
            }
            "translate-plugins" | "translate-selected" | "retry" => start(rpc, &state, action),
            _ => {}
        }
        return;
    }
    match tag {
        SETTINGS => {
            let providers: Vec<_> = data["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| TranslationProvider {
                    key: text(&row["key"]),
                    label: text(&row["label"]),
                    base_url: text(&row["baseUrl"]),
                    model: text(&row["model"]),
                })
                .collect();
            let labels: Vec<_> = providers.iter().map(|row| row.label.clone()).collect();
            let index = providers
                .iter()
                .position(|row| row.key.as_str() == data["provider"].as_str().unwrap_or_default());
            state.set_provider_caption(
                index
                    .map(|index| providers[index].label.trim_end_matches("（默认）"))
                    .unwrap_or_default()
                    .into(),
            );
            state.set_providers(ModelRc::new(VecModel::from(providers)));
            state.set_provider_labels(ModelRc::new(VecModel::from(labels)));
            state.set_provider_index(index.map_or(-1, |index| index as i32));
            state.set_endpoint(text(&data["baseUrl"]));
            state.set_model_name(text(&data["model"]));
            state.set_budget(numeric_text(&data["budget"]));
            state.set_batch_size(numeric_text(&data["batch"]));
            state.set_concurrency(numeric_text(&data["concurrency"]));
            state.set_temperature(numeric_text(&data["temperature"]));
            state.set_cache_enabled(data["useCache"] == true);
            update_key(&state, &data);
        }
        FORM | FINISH_FORM => {
            if tag == FINISH_FORM {
                state.set_finishing_form(false);
            }
            if data["saved"] == false {
                state.set_form_error("无法保存翻译设置".into());
            } else if tag == FINISH_FORM {
                state.set_completed_forms(state.get_completed_forms() + 1);
            }
        }
        CONNECTION => {
            state.set_checking(data["state"] == "checking");
            state.set_connection_error(data["state"] == "error");
            state.set_connection_message(text(&data["message"]));
        }
        DRAFT => {
            state.set_running(data["running"] == true);
            state.set_progress((data["progress"].as_f64().unwrap_or(0.0) / 100.0) as f32);
            state.set_progress_text(text(&data["progressText"]));
            state.set_cost_text(text(&data["costText"]));
            state.set_summary(text(&data["draftSummary"]));
            state.set_acceptable_count(
                data["draftAcceptableCount"].as_i64().unwrap_or_default() as i32
            );
            state.set_can_retry(data["draftCanRetry"] == true);
            state.set_stale(data["draftStale"] == true);
            let rows = data["draft"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| TranslationDraft {
                    source: text(&row["en"]),
                    target: text(&row["zh"]),
                    status: text(&row["status"]),
                    reason: text(&row["reason"]),
                });
            let model = state.get_draft();
            let draft = model
                .as_any()
                .downcast_ref::<VecModel<TranslationDraft>>()
                .expect("translation draft model initialized by bind");
            for (index, row) in rows.enumerate() {
                match draft.row_data(index) {
                    Some(old) if old != row => draft.set_row_data(index, row),
                    None => draft.push(row),
                    _ => {}
                }
            }
            let count = data["draft"].as_array().map_or(0, Vec::len);
            while draft.row_count() > count {
                draft.remove(draft.row_count() - 1);
            }
        }
        _ => {}
    }
}

fn update_key(state: &TranslationState, data: &Value) {
    state.set_has_key(data["hasKey"] == true);
    state.set_key_saved(data["keySaved"] == true);
    state.set_can_restore_key(data["keyCanRestore"] == true);
    state.set_key_hint(text(&data["keyMasked"]));
}

pub(crate) fn error(ui: &Workbench, tag: &str, error: &str) {
    let state = ui.global::<TranslationState>();
    if tag.starts_with(KEY) {
        state.set_saving_key(false);
        state.set_form_error(error.into());
    } else if tag == CONNECTION {
        state.set_checking(false);
        state.set_connection_error(true);
        state.set_connection_message(error.into());
    } else if tag == FORM || tag == FINISH_FORM {
        if tag == FINISH_FORM {
            state.set_finishing_form(false);
        }
        state.set_form_error(error.into());
    }
}
