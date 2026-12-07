use std::{env, fs, path::PathBuf};

use aelocalizer_guard_profile::profile::{
    checkbox_widget_profile, classic_popup_paint_profile, classic_text_profile, draw_candidate,
    parade_vtable, popup_draw_profile, popup_label_profile, popup_menu_profile, popup_profile,
    text_draw_profile,
};
use serde_json::{Map, Value, json};

fn main() {
    let mut args = env::args().skip(1);
    let afterfxlib = PathBuf::from(
        args.next()
            .expect("usage: profile-all <AfterFXLib.dll> <dvaui.dll> [flt.dll]"),
    );
    let dvaui = PathBuf::from(
        args.next()
            .expect("usage: profile-all <AfterFXLib.dll> <dvaui.dll> [flt.dll]"),
    );
    let flt = args.next().map(PathBuf::from).unwrap_or_else(|| {
        afterfxlib
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("flt.dll")
    });
    let mut profiles = Map::new();
    let mut errors = Map::new();
    macro_rules! run {
        ($key:expr, $call:expr) => {
            match $call {
                Ok(value) => {
                    profiles.insert($key.to_owned(), value);
                }
                Err(error) => {
                    errors.insert($key.to_owned(), json!(format!("{error}")));
                }
            }
        };
    }
    let draw = match draw_candidate(&afterfxlib, None, false) {
        Ok(value) => {
            profiles.insert("draw".to_owned(), value.clone());
            Some(value)
        }
        Err(error) => {
            errors.insert("draw".to_owned(), json!(format!("{error}")));
            None
        }
    };
    if let Some(draw) = &draw {
        let mut sites = vec![draw.clone()];
        if let Some(additional) = draw["additional_sites"].as_array() {
            sites.extend(additional.iter().cloned());
        }
        run!("classic_text", classic_text_profile(&afterfxlib, &sites));
    }
    run!("classic_popup", classic_popup_paint_profile(&afterfxlib));
    run!("popup_draw", popup_draw_profile(&dvaui, None, true, false));
    run!("layer_popup", popup_label_profile(&afterfxlib));
    run!("popup_menu", popup_menu_profile(&dvaui));
    run!("popup_profile", popup_profile(&flt, None, true));
    run!("parade", parade_vtable(&flt, None, true));
    run!("text_draw", text_draw_profile(&dvaui, None, true));
    run!("checkbox_widget", checkbox_widget_profile(&dvaui));

    let out = env::var("AELOC_PROFILE_DIR").unwrap_or_default();
    let profiles_text = serde_json::to_string_pretty(&Value::Object(profiles)).expect("profiles");
    let errors_text = serde_json::to_string_pretty(&Value::Object(errors)).expect("errors");
    if out.is_empty() {
        println!("{profiles_text}");
        eprintln!("{errors_text}");
    } else {
        fs::write(format!("{out}/rust-profiles.json"), profiles_text).expect("write profiles");
        fs::write(format!("{out}/rust-errors.json"), errors_text).expect("write errors");
    }
}
