use std::{path::Path, rc::Rc, sync::OnceLock, time::Duration};

use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};

use crate::{SettingsApi, Workbench, clipboard::copy_text, platform, rpc::Rpc};

mod native;

const BACKGROUND_FILTER: &str = concat!(
    "本地图片和视频|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif;*.avif;",
    "*.mp4;*.mov;*.avi;*.mkv;*.webm|",
    "本地图片|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif;*.avif|",
    "本地视频|*.mp4;*.mov;*.avi;*.mkv;*.webm|所有文件|*.*"
);
const PACK_FILTER: &str = "词典包 (*.aeloc)|*.aeloc|所有文件|*.*";
const POLL: &str = "settings/update-poll";
const SAVE_REPOSITORY: &str = "settings/update-repository";

pub(crate) fn bind_font_search(settings: &SettingsApi<'_>) {
    static FONT_NAMES: OnceLock<Vec<(SharedString, String)>> = OnceLock::new();
    settings.on_search_fonts(|query| {
        let query = query.trim().to_lowercase();
        let fonts = FONT_NAMES.get_or_init(|| {
            native::fonts()
                .into_iter()
                .map(|name| (name.as_str().into(), name.to_lowercase()))
                .collect()
        });
        ModelRc::from(Rc::new(VecModel::from(
            fonts
                .iter()
                .filter(|(_, lower)| lower.contains(&query))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>(),
        )))
    });
}

pub(crate) fn mirror_detached(source: &SettingsApi<'_>, target: &SettingsApi<'_>) {
    target.set_ui_font(source.get_ui_font());
    target.set_text_color(source.get_text_color());
    target.set_auto_scan(source.get_auto_scan());
    target.set_startup_with_ae(source.get_startup_with_ae());
    target.set_background_kind(source.get_background_kind());
}

pub(crate) fn pick_text_color(window: &slint::Window, settings: &SettingsApi<'_>) {
    if let Some(color) = native::choose_color(window, settings.get_text_color().as_str()) {
        settings.invoke_change("text-color".into(), color.into());
    }
}

pub(crate) fn bind(ui: &Workbench, rpc: &Rpc) {
    let settings = ui.global::<SettingsApi>();
    bind_font_search(&settings);
    let handle = ui.as_weak();
    let actions = rpc.clone();
    settings.on_action(move |action| {
        let Some(ui) = handle.upgrade() else { return };
        let settings = ui.global::<SettingsApi>();
        let rpc = &actions;
        match action.as_str() {
            "picker-settings" => ui.invoke_picker_settings(),
            "choose-text-color" => pick_text_color(ui.window(), &settings),
            "copy-diagnostic" => {
                let diagnostic = settings.get_diagnostic();
                if diagnostic.is_empty() {
                    return;
                }
                match copy_text(diagnostic.as_str()) {
                    Ok(()) => notice(&ui, "诊断信息已复制到剪贴板".into(), false),
                    Err(error) => notice(&ui, error.into(), true),
                }
            }
            "view-release-page" => {
                let repository = settings.get_update_repository();
                if !repository.is_empty()
                    && let Err(error) = native::open_release_page(ui.window(), repository.as_str())
                {
                    notice(&ui, format!("无法打开发布页：{error}").into(), true);
                }
            }
            "choose-background" => {
                if let Some(path) =
                    platform::choose_file(ui.window(), false, "选择本地背景", BACKGROUND_FILTER)
                {
                    rpc.send(
                        "settings/wallpaper-local",
                        json!({"command":"wallpaper-local","path":path}),
                    );
                }
            }
            "choose-import" => {
                if let Some(path) =
                    platform::choose_file(ui.window(), false, "导入词典包", PACK_FILTER)
                {
                    reset_import(&settings);
                    if rpc.send(
                        "settings/preview-pack",
                        json!({"command":"preview-pack","path":path}),
                    ) {
                        settings.set_pack_path(path.to_string_lossy().as_ref().into());
                        settings.set_pack_pending(true);
                        settings.set_pack_preview("正在读取词典包…".into());
                    }
                }
            }
            "cancel-import" => reset_import(&settings),
            "import-pack" if settings.get_pack_can_import() && !settings.get_pack_pending() => {
                let path = settings.get_pack_path();
                if rpc.send(
                    "settings/import-pack",
                    json!({"command":"import-pack","path":path.as_str()}),
                ) {
                    settings.set_pack_pending(true);
                }
            }
            "choose-export" => {
                if let Some(mut path) =
                    platform::choose_file(ui.window(), true, "导出词典包", PACK_FILTER)
                {
                    if path.extension().is_none() {
                        path.set_extension("aeloc");
                        if path.exists() {
                            notice(
                                &ui,
                                "词典包已存在。请输入完整的 .aeloc 文件名以确认覆盖".into(),
                                true,
                            );
                            return;
                        }
                    }
                    rpc.send(
                        "settings/export-pack",
                        json!({"command":"export-pack","path":path}),
                    );
                }
            }
            command @ ("update-check" | "update-download" | "update-install")
                if !settings.get_update_pending() =>
            {
                if rpc.send(&format!("settings/{command}"), json!({"command":command})) {
                    settings.set_update_pending(true);
                }
            }
            command @ ("open-data-dir" | "open-engine-log" | "open-update-folder") => {
                let resource = match command {
                    "open-data-dir" => "data-directory",
                    "open-engine-log" => "engine-log",
                    _ => "update-directory",
                };
                rpc.send(
                    &format!("settings/{command}"),
                    json!({
                        "command": "resource-path", "resource": resource,
                    }),
                );
            }
            command @ ("data-usage" | "clear-ai-cache" | "diagnostic" | "wallpaper-clear"
            | "reset-appearance") => {
                rpc.send(&format!("settings/{command}"), json!({"command":command}));
            }
            _ => {}
        }
    });

    let handle = ui.as_weak();
    let changes = rpc.clone();
    settings.on_change(move |field, value| {
        let value = value.trim();
        let (tag, request) = match field.as_str() {
            "theme" => (
                "settings/appearance",
                json!({"command":"set-ui-theme","theme":value}),
            ),
            "accent" => (
                "settings/appearance",
                json!({"command":"set-accent","accent":value}),
            ),
            "density" => (
                "settings/appearance",
                json!({"command":"set-density","density":value}),
            ),
            "font-scale" => (
                "settings/appearance",
                json!({"command":"set-font-scale","scale":value}),
            ),
            "ui-font" => (
                "settings/appearance",
                json!({"command":"set-ui-font","name":value}),
            ),
            "text-color" => {
                if !value.is_empty() && color_rgb(value).is_none() {
                    if let Some(ui) = handle.upgrade() {
                        notice(&ui, "请输入 #RGB 或 #RRGGBB 格式的颜色".into(), true);
                    }
                    return;
                }
                (
                    "settings/appearance",
                    json!({"command":"set-text-color","color":value}),
                )
            }
            "update-repository" => {
                let Some(ui) = handle.upgrade() else { return };
                let settings = ui.global::<SettingsApi>();
                if settings.get_repository_save_result() != "saving"
                    && changes.send(
                        SAVE_REPOSITORY,
                        json!({"command":"set-update-repository","repository":value}),
                    )
                {
                    settings.set_repository_save_result("saving".into());
                }
                return;
            }
            "fit" => (
                "settings/wallpaper-fit",
                json!({"command":"wallpaper-adjust","name":"fit","value":value}),
            ),
            "preset" if !value.is_empty() => (
                "settings/wallpaper-preset",
                json!({"command":"wallpaper-preset","name":value}),
            ),
            _ => return,
        };
        changes.send(tag, request);
    });

    let toggles = rpc.clone();
    settings.on_toggle(move |field, enabled| {
        let command = match field.as_str() {
            "auto-scan" => "set-auto-scan",
            "reduce-motion" => "set-reduce-motion",
            "startup" => "set-startup",
            _ => return,
        };
        toggles.send(
            "settings/appearance",
            json!({"command":command,"enabled":enabled}),
        );
    });

    let adjustments = rpc.clone();
    settings.on_adjust(move |field, value| {
        if field == "plate" {
            adjustments.send(
                "settings/appearance",
                json!({"command":"set-plate","plate":value}),
            );
            return;
        }
        let field = field.as_str();
        if matches!(
            field,
            "blur" | "brightness" | "saturation" | "contrast" | "dim" | "glassBlur"
        ) {
            adjustments.send(
                "settings/wallpaper-adjust",
                json!({"command":"wallpaper-adjust","name":field,"value":value}),
            );
        }
    });
}

pub(crate) fn refresh(_: &Workbench, rpc: &Rpc) {
    rpc.send("settings/load", json!({"command":"settings-ui"}));
    rpc.send(
        "settings/wallpaper-state",
        json!({"command":"wallpaper-state"}),
    );
    rpc.send(
        "settings/data-path",
        json!({"command":"resource-path","resource":"data-directory"}),
    );
}

pub(crate) fn reply(ui: &Workbench, rpc: &Rpc, tag: &str, data: Value) {
    let settings = ui.global::<SettingsApi>();
    let text = |key: &str| string(&data[key]);
    if let Some(appearance) = data["appearance"].as_object() {
        settings.set_ui_font(string(&appearance["uiFont"]));
        settings.set_text_color(string(&appearance["textColor"]));
        settings.set_auto_scan(appearance["autoScan"].as_bool().unwrap_or(true));
        settings.set_startup_with_ae(data["startupWithAe"] == true);
        settings.set_cache_entries(
            data["cacheEntries"]
                .as_i64()
                .unwrap_or(0)
                .min(i32::MAX as i64) as i32,
        );
    }

    let update = &data["update"];
    if update.is_object() {
        if matches!(
            tag,
            "settings/update-check" | "settings/update-download" | "settings/update-install"
        ) {
            settings.set_update_pending(false);
        }
        settings.set_update_repository(string(&update["repository"]));
        settings.set_update_state(string(&update["state"]));
        settings.set_update_text(string(&update["text"]));
        settings.set_update_latest(string(&update["latest"]));
        settings.set_update_notes(string(&update["notes"]));
        settings
            .set_update_progress(update["progress"].as_i64().unwrap_or(-1).clamp(-1, 100) as i32);
        if matches!(
            tag,
            "settings/update-check" | "settings/update-download" | "settings/update-install" | POLL
        ) && !matches!(update["exitReady"].as_bool(), Some(true))
            && matches!(
                settings.get_update_state().as_str(),
                "checking" | "downloading" | "installing"
            )
        {
            let rpc = rpc.clone();
            Timer::single_shot(Duration::from_millis(400), move || {
                rpc.send(POLL, json!({"command":"settings-ui"}));
            });
        }
    }

    if data["kind"].is_string() {
        let number = |key: &str, fallback| data[key].as_f64().unwrap_or(fallback) as f32;
        let video = text("video");
        settings.set_background_kind(text("kind"));
        settings.set_background_path(if video.is_empty() {
            text("image")
        } else {
            video
        });
        settings.set_background_preset(text("preset"));
        settings.set_fit(text("fit"));
        settings.set_blur(number("blur", 24.0));
        settings.set_brightness(number("brightness", 94.0));
        settings.set_saturation(number("saturation", 92.0));
        settings.set_contrast(number("contrast", 100.0));
        settings.set_dim(number("dim", 0.22));
        settings.set_glass_blur(number("glassBlur", 0.0));
    }

    match tag {
        "settings/open-engine-log" => {
            if let Err(error) = platform::open_text_file(Path::new(text("path").as_str())) {
                notice(ui, error.to_string().into(), true);
            }
        }
        "settings/open-data-dir" | "settings/open-update-folder" => {
            if let Err(error) = platform::open_folder(Path::new(text("path").as_str())) {
                notice(ui, error.to_string().into(), true);
            }
        }
        "settings/data-path" => settings.set_data_path(text("path")),
        "settings/data-usage" => settings.set_data_usage(text("text")),
        "settings/diagnostic" => settings.set_diagnostic(text("text")),
        "settings/preview-pack" => {
            settings.set_pack_pending(false);
            settings.set_pack_preview(text("preview"));
            settings.set_pack_can_import(data["verified"] == true);
        }
        "settings/import-pack" => {
            reset_import(&settings);
            notice(ui, "词典包已导入".into(), false);
            rpc.send("settings/data-usage", json!({"command":"data-usage"}));
        }
        "settings/export-pack" => notice(ui, "词典包已导出".into(), false),
        "settings/clear-ai-cache" => {
            rpc.send("settings/data-usage", json!({"command":"data-usage"}));
        }
        SAVE_REPOSITORY => {
            settings.set_repository_save_result(
                if data["valid"] == true {
                    "saved"
                } else {
                    "invalid"
                }
                .into(),
            );
            return;
        }
        _ => {}
    }
    let message = text("message");
    if !message.is_empty() {
        notice(
            ui,
            message,
            data["failed"] == true || data["valid"] == false,
        );
    }
}

pub(crate) fn error(ui: &Workbench, tag: &str, message: &str) {
    let settings = ui.global::<SettingsApi>();
    if tag == SAVE_REPOSITORY {
        settings.set_repository_save_result("".into());
    }
    if matches!(
        tag,
        "settings/update-check" | "settings/update-download" | "settings/update-install"
    ) {
        settings.set_update_pending(false);
    }
    if matches!(tag, "settings/preview-pack" | "settings/import-pack") {
        settings.set_pack_pending(false);
        if tag == "settings/preview-pack" {
            settings.set_pack_preview(message.into());
        }
    }
}

fn reset_import(settings: &SettingsApi<'_>) {
    settings.set_pack_pending(false);
    settings.set_pack_can_import(false);
    settings.set_pack_path("".into());
    settings.set_pack_preview("".into());
}

fn notice(ui: &Workbench, text: SharedString, error: bool) {
    ui.set_notice(text);
    ui.set_notice_error(error);
}

fn string(value: &Value) -> SharedString {
    value.as_str().unwrap_or_default().into()
}

pub(crate) fn color_rgb(color: &str) -> Option<u32> {
    let digits = color.strip_prefix('#')?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(digits, 16).ok()?;
    match digits.len() {
        3 => {
            let red = ((rgb >> 8) & 0xf) * 17;
            let green = ((rgb >> 4) & 0xf) * 17;
            let blue = (rgb & 0xf) * 17;
            Some((red << 16) | (green << 8) | blue)
        }
        6 => Some(rgb),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::color_rgb;

    #[test]
    fn custom_text_color_accepts_legacy_short_and_full_hex() {
        assert_eq!(color_rgb("#AbC"), Some(0xaabbcc));
        assert_eq!(color_rgb("#112233"), Some(0x112233));
        assert_eq!(color_rgb("#xyz"), None);
        assert_eq!(color_rgb("#ABC123FF"), None);
    }
}
