use std::{
    collections::{HashMap, HashSet},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    CaptureBatch, CaptureHistoryTerm, CaptureOption, CaptureState, CaptureTerm, Workbench,
    clipboard::copy_text, rpc::Rpc,
};

pub(crate) fn bind(ui: &Workbench, rpc: &Rpc) {
    let state = ui.global::<CaptureState>();
    let weak = ui.as_weak();
    let channel = rpc.clone();
    state.on_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            perform(&ui, &channel, action.as_str());
        }
    });
    let weak = ui.as_weak();
    state.on_edit_term(move |index, raw| {
        weak.upgrade().map_or(raw.clone(), |ui| {
            edit_term(&ui.global::<CaptureState>(), index, raw)
        })
    });
    let channel = rpc.clone();
    state.on_enable_auto(move |enabled| {
        channel.send(
            "capture/auto",
            json!({
                "command":"set-auto-translation", "enabled":enabled, "history":false
            }),
        );
    });
}

pub(crate) fn refresh(_: &Workbench, rpc: &Rpc) {
    rpc.send(
        "capture/auto",
        json!({"command":"capture-poll","history":false}),
    );
}

fn perform(ui: &Workbench, rpc: &Rpc, action: &str) {
    let state = ui.global::<CaptureState>();
    match action {
        "capture-missing" | "quiet-capture" | "corpus-full-diff" | "capture-catalog" => {
            let (tag, command) = match action {
                "quiet-capture" => ("capture/quiet", "capture-missing"),
                "corpus-full-diff" => ("capture/corpus", action),
                "capture-catalog" => ("capture/catalog", action),
                _ => ("capture/items", action),
            };
            if action != "quiet-capture" {
                state.set_feedback(Default::default());
            }
            if !state.get_capture_running()
                && !state.get_catalog_running()
                && rpc.send(tag, json!({"command": command}))
            {
                state.set_capture_running(true);
            }
        }
        "poll-catalog" => {
            rpc.send("capture/catalog", json!({"command":"capture-catalog-poll"}));
        }
        "open-options" => {
            state.set_include_verified(false);
            state.set_option_completed(false);
            fetch_options(&state, rpc);
        }
        "effect-options" => fetch_options(&state, rpc),
        "choose-option" => choose_option(&state),
        "save-option" => {
            if !state.get_option_saving() && let Some(option) = selected_option(&state)
                && rpc.send("capture/option-saved", json!({
                    "command":"save-effect-option", "effect":option.term.effect.as_str(),
                    "parameter":option.term.parameter.as_str(), "en":option.term.source.as_str(),
                    "zh":state.get_option_target().trim(),
                }))
            {
                state.set_option_saving(true);
            }
        }
        "filter-terms" => filter_terms(&state),
        "parse" => parse_pasted_terms(&state),
        "copy" => {
            let text = state
                .get_terms()
                .iter()
                .map(|row| row.source.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            match copy_text(&text) {
                Ok(()) => feedback(&state, "已复制英文清单", false),
                Err(error) => feedback(&state, &error, true),
            }
        }
        "commit-words" => {
            let staged = filled_rows(&state);
            let pairs: Vec<_> = staged
                .iter()
                .map(|row| {
                    json!({
                        "en":row.source.as_str(), "zh":row.target.as_str()
                    })
                })
                .collect();
            if !pairs.is_empty()
                && rpc.send(
                    "capture/committed",
                    json!({"command":"commit-captured-words","pairs":pairs}),
                )
            {
                state.set_submitted_terms(model(staged));
            }
        }
        "capture-history" => {
            rpc.send("capture/history", json!({"command":"capture-history"}));
        }
        "translate-composition" | "retry-pending" => {
            let command = if action == "retry-pending" {
                "capture-retry"
            } else {
                "translate-composition"
            };
            rpc.send("capture/auto", json!({"command":command,"history":false}));
        }
        "choose-batch" | "filter-history" => filter_history(&state),
        "lock-history" => {
            if let Some(batch) = selected_batch(&state)
                && let Some(index) = usize::try_from(state.get_history_index()).ok()
                && let Some(row) = state.get_history_terms().row_data(index)
            {
                if rpc.send(
                    "capture/history-updated",
                    json!({
                        "command":"lock-auto-translation", "batchId":batch.id.as_str(),
                        "kind":row.term.kind.as_str(), "effect":row.term.effect.as_str(),
                        "parameter":row.term.parameter.as_str(), "en":row.term.source.as_str(),
                        "zh":state.get_history_target().trim(),
                    }),
                ) {
                    state.set_history_saving(true);
                }
            }
        }
        "undo-history" => {
            if let Some(batch) = selected_batch(&state)
                && rpc.send(
                    "capture/history-updated",
                    json!({
                        "command":"undo-auto-translation", "batchId":batch.id.as_str()
                    }),
                )
            {
                state.set_confirm_undo(false);
                state.set_history_saving(true);
            }
        }
        _ => {}
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn text(value: &Value) -> SharedString {
    value.as_str().unwrap_or_default().into()
}

fn term(data: &Value) -> CaptureTerm {
    let reason = data["reason"]
        .as_str()
        .or_else(|| data["why"].as_str())
        .unwrap_or_default();
    let state = if data["stuck"] == true {
        "stuck"
    } else if data["same"] == true {
        "same"
    } else if data["junk"] == true {
        "junk"
    } else {
        ""
    };
    let kind = match data["kind"].as_str() {
        Some(kind @ ("enum" | "checkbox" | "effect" | "manual")) => kind,
        _ => "param",
    };
    CaptureTerm {
        source: text(&data["en"]),
        target: text(&data["zh"]),
        kind: kind.into(),
        effect: text(&data["effect"]),
        parameter: text(&data["parameter"]),
        reason: reason.into(),
        state: state.into(),
        origin: Default::default(),
    }
}

fn feedback(state: &CaptureState, message: &str, error: bool) {
    state.set_feedback(message.into());
    state.set_feedback_error(error);
}

fn filter_terms(state: &CaptureState) {
    let terms = state.get_terms();
    let kind = match state.get_term_filter() {
        1 => "param",
        2 => "enum",
        3 => "checkbox",
        4 => "effect",
        5 => "manual",
        _ => "",
    };
    state.set_displayed_terms(model(
        terms
            .iter()
            .filter(|row| kind.is_empty() || row.kind == kind)
            .collect(),
    ));
    state.set_filled(filled_rows(state).len() as i32);
}

fn filled_rows(state: &CaptureState) -> Vec<CaptureTerm> {
    let mut seen = HashSet::new();
    state
        .get_terms()
        .iter()
        .filter(|row| !row.target.trim().is_empty() && seen.insert(row.source.to_lowercase()))
        .collect()
}

fn edit_term(state: &CaptureState, index: i32, raw: SharedString) -> SharedString {
    let Ok(index) = usize::try_from(index) else {
        return raw;
    };
    let visible = state.get_displayed_terms();
    if !raw.contains('\n') {
        if let Some(row) = visible.row_data(index) {
            update_drafts(
                state,
                HashMap::from([(row.source.to_lowercase(), raw.clone())]),
            );
        }
        return raw;
    }
    let lines = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut first = SharedString::default();
    let drafts = visible
        .iter()
        .skip(index)
        .zip(lines)
        .enumerate()
        .map(|(offset, (row, line))| {
            let translation = SharedString::from(line);
            if offset == 0 {
                first = translation.clone();
            }
            (row.source.to_lowercase(), translation)
        })
        .collect();
    update_drafts(state, drafts);
    first
}

fn update_drafts(state: &CaptureState, drafts: HashMap<String, SharedString>) {
    for terms in [state.get_terms(), state.get_displayed_terms()] {
        for (index, mut row) in terms.iter().enumerate() {
            if let Some(target) = drafts.get(&row.source.to_lowercase())
                && *target != row.target
            {
                row.target = target.clone();
                terms.set_row_data(index, row);
            }
        }
    }
    state.set_filled(filled_rows(state).len() as i32);
}

fn parse_pasted_terms(state: &CaptureState) {
    let mut rows: Vec<_> = state.get_terms().iter().collect();
    let mut manual = rows
        .iter()
        .filter(|row| row.kind == "manual")
        .map(|row| row.source.to_lowercase())
        .collect::<HashSet<_>>();
    let mut drafts = filled_rows(state)
        .into_iter()
        .map(|row| (row.source.to_lowercase(), row.target))
        .collect::<HashMap<_, _>>();
    for line in state.get_paste().lines() {
        let line = line.trim();
        let split = ["→", "->", "=", "\t"]
            .iter()
            .filter_map(|separator| line.find(separator).map(|at| (at, separator.len())))
            .min_by_key(|&(at, _)| at);
        let (source, target) = match split {
            Some((at, size)) => (line[..at].trim(), line[at + size..].trim()),
            None => (line, ""),
        };
        if source.is_empty() {
            continue;
        }
        let key = source.to_lowercase();
        if manual.insert(key.clone()) {
            rows.push(CaptureTerm {
                source: source.into(),
                kind: "manual".into(),
                ..Default::default()
            });
        }
        if !target.is_empty() {
            drafts.insert(key, target.into());
        }
    }
    state.set_terms(model(rows));
    state.set_paste(Default::default());
    if !matches!(state.get_term_filter(), 0 | 5) {
        state.set_term_filter(0);
    }
    filter_terms(state);
    update_drafts(state, drafts);
}

fn fetch_options(state: &CaptureState, rpc: &Rpc) {
    if rpc.send(
        "capture/options",
        json!({
            "command":"effect-options","includeVerified":state.get_include_verified()
        }),
    ) {
        state.set_option_index(-1);
        state.set_option_target(Default::default());
        state.set_option_message("正在读取下拉选项…".into());
        state.set_option_loading(true);
    }
}

fn selected_option(state: &CaptureState) -> Option<CaptureOption> {
    let index = usize::try_from(state.get_option_index()).ok()?;
    state.get_options().row_data(index)
}

fn choose_option(state: &CaptureState) {
    let target = selected_option(state)
        .map(|row| row.term.target)
        .unwrap_or_default();
    state.set_option_target(target);
}

fn selected_batch(state: &CaptureState) -> Option<CaptureBatch> {
    let index = usize::try_from(state.get_batch_index()).ok()?;
    state.get_batches().row_data(index)
}

fn filter_history(state: &CaptureState) {
    let filter = state.get_history_filter();
    let entries = selected_batch(state)
        .map(|batch| {
            batch
                .rows
                .iter()
                .filter(|row| match filter {
                    1 => row.term.kind == "param",
                    2 => row.term.kind == "enum",
                    3 => row.locked,
                    _ => true,
                })
                .collect()
        })
        .unwrap_or_default();
    state.set_history_terms(model(entries));
    state.set_history_index(-1);
    state.set_history_target(Default::default());
    state.set_confirm_undo(false);
}

fn history_age(created: &Value) -> String {
    if let Some(created) = created.as_str() {
        return created.to_owned();
    }
    let Some(created) = created.as_u64() else {
        return String::new();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    match now.saturating_sub(created) {
        0..=59 => "刚刚".into(),
        elapsed @ 60..=3599 => format!("{} 分钟前", elapsed / 60),
        elapsed @ 3600..=86399 => format!("{} 小时前", elapsed / 3600),
        elapsed => format!("{} 天前", elapsed / 86400),
    }
}

pub(crate) fn observe_auto(ui: &Workbench, data: &Value) {
    if !data.is_object() {
        return;
    }
    let state = ui.global::<CaptureState>();
    state.set_auto_available(data["available"] == true);
    state.set_auto_enabled(data["enabled"] == true);
    state.set_auto_running(data["running"] == true);
    state.set_auto_can_retry(data["canRetry"] == true);
    state.set_auto_status(text(&data["status"]));
    let pending: Vec<_> = data["pending"]
        .as_array()
        .into_iter()
        .flatten()
        .map(term)
        .collect();
    if state.get_pending().iter().ne(pending.iter().cloned()) {
        state.set_pending(model(pending));
    }
    if let Some(history) = data["history"].as_array() {
        let selected = selected_batch(&state).map(|batch| batch.id);
        let batches: Vec<_> = history
            .iter()
            .map(|batch| {
                let count = batch["count"].as_u64().unwrap_or_default();
                let origin = batch["origin"].as_str().unwrap_or_default();
                let created = history_age(&batch["created"]);
                let label = [origin.to_owned(), created, format!("{count} 条")]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                let rows: Vec<_> = batch["rows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|row| CaptureHistoryTerm {
                        term: term(row),
                        locked: row["locked"] == true,
                    })
                    .collect();
                CaptureBatch {
                    id: text(&batch["id"]),
                    label: label.into(),
                    rows: model(rows),
                }
            })
            .collect();
        let index = batches
            .iter()
            .position(|batch| Some(&batch.id) == selected.as_ref())
            .map_or(if batches.is_empty() { -1 } else { 0 }, |index| {
                index as i32
            });
        state.set_batch_labels(model(
            batches.iter().map(|batch| batch.label.clone()).collect(),
        ));
        state.set_batches(model(batches));
        state.set_batch_index(index);
        filter_history(&state);
    }
}

pub(crate) fn reply(ui: &Workbench, rpc: &Rpc, tag: &str, data: Value) {
    let state = ui.global::<CaptureState>();
    match tag {
        "capture/items" | "capture/quiet" | "capture/corpus" | "capture/catalog" => {
            state.set_capture_running(false);
            if tag == "capture/catalog" {
                state.set_catalog_running(data["running"] == true);
            }
            if data["running"] == true {
                return;
            }
            if let Some(items) = data["items"].as_array() {
                let live = matches!(tag, "capture/items" | "capture/quiet");
                let origin = if live { "live" } else { "additional" };
                let retained = state.get_terms();
                let drafts = filled_rows(&state)
                    .into_iter()
                    .map(|row| (row.source.to_lowercase(), row.target))
                    .collect::<HashMap<_, _>>();
                let mut seen = HashSet::new();
                let rows: Vec<_> = retained
                    .iter()
                    .filter(|row| !live || row.origin != "live" || !row.target.trim().is_empty())
                    .chain(items.iter().map(|item| {
                        let mut row = term(item);
                        row.origin = origin.into();
                        if let Some(target) = drafts.get(&row.source.to_lowercase()) {
                            row.target = target.clone();
                        }
                        row
                    }))
                    .filter(|row| {
                        !row.source.is_empty()
                            && seen.insert((row.source.to_lowercase(), row.kind.clone()))
                    })
                    .collect();
                if retained.iter().ne(rows.iter().cloned()) {
                    state.set_terms(model(rows));
                    filter_terms(&state);
                }
                if data["available"] != false || live {
                    state.set_seen(data["seen"].as_u64().unwrap_or_default() as i32);
                }
                if tag != "capture/quiet" {
                    state.set_extracted(true);
                }
            }
            let message = data["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    data["channels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("；")
                });
            if tag != "capture/quiet" || data["available"] == true || !message.is_empty() {
                state.set_capture_message(message.into());
            }
        }
        "capture/options" => {
            state.set_option_loading(false);
            let options: Vec<_> = data["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| CaptureOption {
                    label: text(&row["label"]),
                    term: term(row),
                })
                .collect();
            state.set_option_labels(model(
                options.iter().map(|option| option.label.clone()).collect(),
            ));
            state.set_options(model(options));
            state.set_option_message(text(&data["message"]));
        }
        "capture/committed" => {
            if data["saved"].as_u64().unwrap_or_default() != 0 {
                let submitted: HashMap<_, _> = state
                    .get_submitted_terms()
                    .iter()
                    .map(|row| (row.source.to_lowercase(), row.target))
                    .collect();
                let rows = state
                    .get_terms()
                    .iter()
                    .filter(|row| submitted.get(&row.source.to_lowercase()) != Some(&row.target))
                    .collect();
                state.set_terms(model(rows));
                filter_terms(&state);
                rpc.send("capture/items", json!({"command":"capture-missing"}));
            }
            state.set_submitted_terms(Default::default());
            feedback(&state, data["message"].as_str().unwrap_or_default(), false);
        }
        "capture/option-saved" => {
            state.set_option_saving(false);
            state.set_option_completed(true);
            feedback(&state, data["message"].as_str().unwrap_or_default(), false);
        }
        "capture/auto" => observe_auto(ui, &data),
        "capture/history" => {
            observe_auto(ui, &data);
            state.set_history_saving(false);
        }
        "capture/history-updated" => {
            feedback(&state, data["message"].as_str().unwrap_or_default(), false);
            if !rpc.send("capture/history", json!({"command":"capture-history"})) {
                state.set_history_saving(false);
            }
        }
        _ => {}
    }
}

pub(crate) fn error(ui: &Workbench, tag: &str, message: &str) {
    let state = ui.global::<CaptureState>();
    match tag {
        "capture/committed" => state.set_submitted_terms(Default::default()),
        "capture/catalog" | "capture/items" | "capture/corpus" | "capture/quiet" => {
            state.set_capture_running(false);
            if tag == "capture/catalog" {
                state.set_catalog_running(false);
            }
        }
        "capture/options" => {
            state.set_option_loading(false);
            state.set_option_message(message.into());
        }
        "capture/option-saved" => {
            state.set_option_saving(false);
            state.set_option_message(message.into());
        }
        "capture/history" | "capture/history-updated" => state.set_history_saving(false),
        _ => {}
    }
    feedback(&state, message, true);
}
