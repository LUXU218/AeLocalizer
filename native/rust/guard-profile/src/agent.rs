//! Production profile pipeline and rendered Frida agent source.
//!
//! The JS template is extracted verbatim from `runtime/param_draw_hook.py` by
//! this crate's build script; only the same placeholder substitutions the
//! Python runtime performs are applied here.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::{
    pe::{Result, mismatch},
    profile::{
        abspath, checkbox_widget_profile, classic_popup_paint_profile, classic_text_profile,
        draw_candidate, popup_draw_profile, popup_label_profile, popup_menu_profile,
        text_draw_profile,
    },
};

pub const PARAM_DRAW_HOOK_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/param_draw_hook.js"));

#[derive(Debug, Clone)]
pub struct ProductionProfiles {
    pub draw: Value,
    pub text: Value,
    pub checkbox_widget: Value,
    pub popup: Value,
    pub popup_menu: Value,
    pub classic_popup: Value,
    pub classic_text: Value,
    pub layer_popup: Value,
    pub popup_error: String,
}

fn ae_year(path: &Path, draw: &Value) -> i32 {
    let text = abspath(path);
    let lower = text.to_ascii_lowercase();
    if let Some(index) = lower.find("after effects ") {
        let rest = &text[index + "after effects ".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() == 4
            && let Ok(year) = digits.parse::<i32>()
        {
            return year;
        }
    }
    let known = draw["known_version"].as_str().unwrap_or("");
    let head = known.split('.').next().unwrap_or("");
    if let Ok(major) = head.parse::<i32>()
        && major >= 18
    {
        return 2000 + major;
    }
    0
}

pub fn derive_production(afterfxlib: &Path, dvaui: &Path) -> Result<ProductionProfiles> {
    let draw = draw_candidate(afterfxlib, None, false)?;
    let year = ae_year(afterfxlib, &draw);
    Ok(build_production_profiles(
        afterfxlib, dvaui, draw, year, true,
    ))
}

/// Derive a language agent from an adapter already verified against the live
/// editor by the Guard. The exact draw fingerprint and code shape must still agree.
pub fn derive_adopted_production(
    afterfxlib: &Path,
    dvaui: &Path,
    version: &str,
    draw_sha: &str,
    popup_layout_verified: bool,
) -> Result<ProductionProfiles> {
    if draw_sha.len() != 64 || !draw_sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(mismatch("adopted AfterFXLib fingerprint must be a SHA-256"));
    }
    let parts = version
        .split('.')
        .map(str::parse::<i32>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| mismatch("adopted AE build must be numeric"))?;
    let [major, ..] = parts.as_slice() else {
        return Err(mismatch("adopted AE build must have four parts"));
    };
    if parts.len() != 4 || !parts.iter().all(|part| *part >= 0) {
        return Err(mismatch(
            "adopted AE build must have four nonnegative parts",
        ));
    }
    let year = major
        .checked_add(2000)
        .ok_or_else(|| mismatch("adopted AE major version overflow"))?;
    let mut draw = draw_candidate(afterfxlib, Some(draw_sha), true)?;
    draw["verified_build"] = json!(true);
    draw["local_version"] = json!(version);
    Ok(build_production_profiles(
        afterfxlib,
        dvaui,
        draw,
        year,
        popup_layout_verified,
    ))
}

fn build_production_profiles(
    afterfxlib: &Path,
    dvaui: &Path,
    draw: Value,
    year: i32,
    popup_layout_verified: bool,
) -> ProductionProfiles {
    let text = if year >= 2026 && dvaui.is_file() {
        match text_draw_profile(dvaui, None, true) {
            Ok(mut profile) => {
                if let Ok(path) = crate::profile::widget_stream_path_profile(afterfxlib, dvaui) {
                    profile["stream_path"] = path;
                }
                profile
            }
            Err(_) => Value::Object(Map::new()),
        }
    } else {
        Value::Object(Map::new())
    };
    let checkbox_widget = if !text.as_object().is_some_and(Map::is_empty) {
        checkbox_widget_profile(dvaui).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let checkbox_profile = if draw["kind"] == "afterfxlib_checkbox" {
        Some(json!({
            "path": draw["path"].clone(),
            "draw_export": draw["draw_export"].clone(),
        }))
    } else {
        None
    };
    let classic_text_sites: Vec<Value> = if checkbox_profile.is_some() {
        Vec::new()
    } else {
        let mut sites = vec![draw.clone()];
        if let Some(additional) = draw["additional_sites"].as_array() {
            sites.extend(additional.iter().cloned());
        }
        sites
    };
    let classic_text = classic_text_profile(afterfxlib, &classic_text_sites).unwrap_or(Value::Null);

    let mut profiles = ProductionProfiles {
        draw,
        text,
        checkbox_widget,
        popup: Value::Null,
        popup_menu: Value::Null,
        classic_popup: Value::Null,
        classic_text,
        layer_popup: Value::Null,
        popup_error: String::new(),
    };
    if popup_layout_verified {
        complete_popup_profiles(afterfxlib, dvaui, &mut profiles);
    } else {
        profiles.popup_error = "local adapter has no verified popup layout".to_owned();
    }
    profiles
}

fn complete_popup_profiles(afterfxlib: &Path, dvaui: &Path, profiles: &mut ProductionProfiles) {
    let text_active = !profiles.text.as_object().is_some_and(Map::is_empty);
    profiles.popup_menu = match popup_menu_profile(dvaui) {
        Ok(profile) => profile,
        Err(error) => {
            if text_active {
                profiles.popup_error = error.to_string().chars().take(160).collect();
            }
            Value::Null
        }
    };
    profiles.classic_popup = classic_popup_paint_profile(afterfxlib).unwrap_or(Value::Null);
    if !profiles.popup_menu.is_null() || !profiles.classic_popup.is_null() {
        let scoped = !profiles.popup_menu.is_null() && !text_active;
        match popup_draw_profile(dvaui, None, true, scoped) {
            Ok(mut profile) => {
                if let Some(object) = profile.as_object_mut() {
                    if !profiles.popup_menu.is_null() {
                        object.insert("menu".to_owned(), profiles.popup_menu.clone());
                    }
                    if !profiles.classic_popup.is_null() {
                        object.insert("classic".to_owned(), profiles.classic_popup.clone());
                    }
                    if profiles.popup_menu.is_null() {
                        object.insert("supplemental".to_owned(), json!(true));
                    }
                }
                profiles.popup = profile;
                profiles.popup_error.clear();
            }
            Err(error) => {
                if text_active && !profiles.popup_menu.is_null() {
                    profiles.popup_error = error.to_string().chars().take(160).collect();
                }
            }
        }
    }
    profiles.layer_popup = popup_label_profile(afterfxlib).unwrap_or(Value::Null);
}

pub fn render_agent(profiles: &ProductionProfiles, mapping: &Map<String, Value>) -> Result<String> {
    let draw = &profiles.draw;
    let checkbox_profile = if draw["kind"] == "afterfxlib_checkbox" {
        json!({
            "path": draw["path"].clone(),
            "draw_export": draw["draw_export"].clone(),
        })
    } else {
        Value::Null
    };
    let extra_sites = {
        let mut sites = draw["additional_sites"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(checkboxes) = draw["checkbox_sites"].as_array() {
            for site in checkboxes {
                let mut object = site.as_object().cloned().unwrap_or_default();
                object.insert("kind".to_owned(), json!("checkbox"));
                sites.push(Value::Object(object));
            }
        }
        Value::Array(sites)
    };
    let text_json = if profiles.text.as_object().is_some_and(Map::is_empty) {
        Value::Null
    } else {
        profiles.text.clone()
    };
    let mut source = PARAM_DRAW_HOOK_JS.to_owned();
    let replacements: [(&str, String); 14] = [
        ("__MAP__", json_text(&Value::Object(mapping.clone()))),
        ("__CHECKBOX_PROFILE__", json_text(&checkbox_profile)),
        ("__CLASSIC_TEXT__", json_text(&profiles.classic_text)),
        ("__EXTRA_SITES__", json_text(&extra_sites)),
        ("__POPUP__", json_text(&profiles.popup)),
        ("__LAYER_POPUP__", json_text(&profiles.layer_popup)),
        ("__CHECKBOX_WIDGET__", json_text(&profiles.checkbox_widget)),
        ("__TEXT__", json_text(&text_json)),
        (
            "__PRE_RVA__",
            format!("{:#x}", draw["pre_rva"].as_u64().unwrap_or(0)),
        ),
        (
            "__CALL_RVA__",
            format!("{:#x}", draw["call_rva"].as_u64().unwrap_or(0)),
        ),
        (
            "__RET_RVA__",
            format!("{:#x}", draw["ret_rva"].as_u64().unwrap_or(0)),
        ),
        ("__PRE_BYTES__", json_text(&draw["pre_bytes"])),
        ("__CALL_BYTES__", json_text(&draw["call_bytes"])),
        ("__RET_HEX__", json_text(&draw["ret_bytes"])),
    ];
    for (placeholder, value) in replacements {
        source = source.replace(placeholder, &value);
    }
    let slot = draw["arg_slot"].as_u64().unwrap_or(0);
    source = source.replace("__SLOT__", &slot.to_string());
    assert!(
        !source.contains("__MAP__")
            && !source.contains("__PRE_RVA__")
            && !source.contains("__SLOT__"),
        "unreplaced agent placeholder"
    );
    Ok(source)
}

/// Python-compatible `json.dumps(value, ensure_ascii=False)` for the subset
/// used by the template: separators are `, ` / `: `, object keys keep their
/// sorted order here, strings are emitted as raw UTF-8, and floats use
/// shortest-roundtrip formatting.
pub fn json_text(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            for (index, (key, item)) in object.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_string(key, out);
                out.push_str(": ");
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

pub fn dvaui_beside(afterfxlib: &Path) -> PathBuf {
    afterfxlib
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("dvaui.dll")
}
