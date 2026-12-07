use slint::{ComponentHandle, PlatformError};

use crate::{SettingsApi, SettingsWorkspace, Theme, Workbench, input, pages::settings};

pub(crate) fn create(workbench: &Workbench) -> Result<SettingsWorkspace, PlatformError> {
    let window = SettingsWorkspace::new()?;
    input::install_popup_dismissal(window.window());
    let api = window.global::<SettingsApi>();
    settings::bind_font_search(&api);
    let main = workbench.as_weak();
    let detached = window.as_weak();
    api.on_action(move |action| {
        let (Some(main), Some(detached)) = (main.upgrade(), detached.upgrade()) else {
            return;
        };
        if action.as_str() == "choose-text-color" {
            settings::pick_text_color(detached.window(), &detached.global::<SettingsApi>());
        } else {
            main.global::<SettingsApi>().invoke_action(action);
        }
        detached.set_notice(main.get_notice());
    });

    let main = workbench.as_weak();
    let detached = window.as_weak();
    api.on_change(move |field, value| {
        if let (Some(main), Some(detached)) = (main.upgrade(), detached.upgrade()) {
            main.global::<SettingsApi>().invoke_change(field, value);
            detached.set_notice(main.get_notice());
        }
    });
    let main = workbench.as_weak();
    api.on_toggle(move |field, value| {
        if let Some(main) = main.upgrade() {
            main.global::<SettingsApi>().invoke_toggle(field, value);
        }
    });
    Ok(window)
}

pub(crate) fn sync(window: &SettingsWorkspace, workbench: &Workbench) {
    let source = workbench.global::<Theme>();
    let target = window.global::<Theme>();
    target.set_mode(source.get_mode());
    target.set_accent_key(source.get_accent_key());
    target.set_density(source.get_density());
    target.set_font_scale(source.get_font_scale());
    target.set_font_family(source.get_font_family());
    target.set_reduce_motion(source.get_reduce_motion());
    target.set_text_custom(source.get_text_custom());
    settings::mirror_detached(
        &workbench.global::<SettingsApi>(),
        &window.global::<SettingsApi>(),
    );
    window.set_ready(workbench.get_service_ready());
    window.set_app_version(workbench.get_app_version());
    window.set_notice(workbench.get_notice());
}
