//! Capture snapshot publishing, ported from `_write_capture`.
//!
//! One session owns these five files. They are cleared when a new managed
//! session starts so the capture page cannot show a previous AE session.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use serde_json::{Map, Value, json};

pub const CAPTURE_FILES: [&str; 5] = [
    "all_param_names.json",
    "renamed_names.json",
    "rename_miss.json",
    "enum_missing.json",
    "label_diagnostics.json",
];

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, thiserror::Error)]
#[error("capture publish failed: {0}")]
pub struct CaptureError(String);

pub fn write_capture(out_dir: &Path, observation: &Value) -> Result<(), CaptureError> {
    let observation = observation
        .as_object()
        .ok_or_else(|| CaptureError("observation is not an object".to_owned()))?;
    let all_names = sorted_keys(observation, "seen")?;
    let applied = sorted_keys(observation, "applied")?;
    let enum_missing = sorted_keys(observation, "enum_seen")?;
    let miss = miss_rows(observation)?;
    let rows = array_or_empty(observation, "diagnostics");
    let scopes = array_or_empty(observation, "scopes");
    let definitions = array_or_empty(observation, "popup_definitions");
    let host = observation.get("host").cloned().unwrap_or(Value::Null);
    let diagnostics = json!({
        "rows": rows,
        "miss": miss.clone(),
        "scopes": scopes,
        "host": host,
        "popup_definitions": definitions,
    });

    let payloads = [
        ("all_param_names.json", Value::Array(all_names)),
        ("renamed_names.json", Value::Array(applied)),
        ("rename_miss.json", Value::Array(miss)),
        ("enum_missing.json", Value::Array(enum_missing)),
        ("label_diagnostics.json", diagnostics),
    ];
    fs::create_dir_all(out_dir)
        .map_err(|error| CaptureError(format!("create output directory: {error}")))?;
    let mut first_error = None;
    for (name, payload) in payloads {
        if let Err(error) = atomic_json(&out_dir.join(name), &payload) {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub fn clear_capture(out_dir: &Path) {
    for name in CAPTURE_FILES {
        let _ = fs::remove_file(out_dir.join(name));
    }
}

fn sorted_keys(object: &Map<String, Value>, name: &str) -> Result<Vec<Value>, CaptureError> {
    let value = object.get(name);
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    if value.as_array().is_some_and(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let Some(value) = value.as_object() else {
        return Err(CaptureError(format!("{name} is not an object")));
    };
    let keys: BTreeSet<&String> = value.keys().collect();
    Ok(keys
        .into_iter()
        .map(|key| Value::String(key.clone()))
        .collect())
}

fn miss_rows(object: &Map<String, Value>) -> Result<Vec<Value>, CaptureError> {
    let Some(value) = object.get("miss").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    if value.as_array().is_some_and(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let Some(value) = value.as_object() else {
        return Err(CaptureError("miss is not an object".to_owned()));
    };
    let keys: BTreeSet<&String> = value.keys().collect();
    Ok(keys
        .into_iter()
        .take(2000)
        .map(|key| {
            let why = value
                .get(key)
                .map(value_text)
                .unwrap_or_default()
                .chars()
                .take(40)
                .collect::<String>();
            json!({"en": key, "why": why})
        })
        .collect())
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn array_or_empty(object: &Map<String, Value>, name: &str) -> Value {
    match object.get(name) {
        None | Some(Value::Null) => json!([]),
        Some(value) => value.clone(),
    }
}

fn atomic_json(path: &Path, payload: &Value) -> Result<(), CaptureError> {
    let directory = path
        .parent()
        .ok_or_else(|| CaptureError("output path has no parent".to_owned()))?;
    fs::create_dir_all(directory)
        .map_err(|error| CaptureError(format!("create output directory: {error}")))?;
    let temp = temp_path(path);
    let result = (|| -> Result<(), CaptureError> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|error| CaptureError(format!("serialize capture: {error}")))?;
        let mut file =
            File::create(&temp).map_err(|error| CaptureError(format!("create temp: {error}")))?;
        file.write_all(&bytes)
            .map_err(|error| CaptureError(format!("write temp: {error}")))?;
        file.sync_all()
            .map_err(|error| CaptureError(format!("flush temp: {error}")))?;
        drop(file);
        for attempt in 0..40 {
            match fs::rename(&temp, path) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 39 =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    return Err(CaptureError(format!("replace capture: {error}")));
                }
            }
        }
        Err(CaptureError("replace capture: retry exhausted".to_owned()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn temp_path(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "{}.tmp.{}.{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("capture.json"),
        std::process::id(),
        sequence
    );
    path.with_file_name(name)
}
