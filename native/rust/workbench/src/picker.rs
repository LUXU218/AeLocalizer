use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use serde_json::{Value, json};
use slint::{
    CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode,
    VecModel,
    platform::Key,
    winit_030::{WinitWindowAccessor, winit::platform::windows::WindowExtWindows},
};

use crate::{EffectPicker, PickerRow, Theme, platform, rpc::Rpc};

const PREFERENCES: &str = "picker/preferences";
type ShortcutCheck = Box<dyn Fn(&str) -> Result<(), &'static str>>;

enum SelectionEdit {
    AddCurrent,
    AddEffect(SharedString),
    RemoveEffect(i32),
}

pub(crate) struct Picker {
    rpc: Rpc,
    settings: RefCell<Value>,
    window: RefCell<Option<EffectPicker>>,
    generation: Cell<u64>,
    remote_open: Cell<bool>,
    view_pending: Cell<bool>,
    refresh_needed: Cell<bool>,
    pending_edit: Cell<Option<SelectionEdit>>,
    shortcut_ok: Cell<bool>,
    shortcut_changed: RefCell<Option<Box<dyn Fn()>>>,
    shortcut_check: RefCell<Option<ShortcutCheck>>,
    placement: Cell<Option<platform::PickerPlacement>>,
    received_focus: Cell<bool>,
    source_window: Cell<isize>,
    timer: Timer,
}

impl Picker {
    pub(crate) fn new(rpc: Rpc) -> Rc<Self> {
        Rc::new(Self {
            rpc,
            settings: RefCell::new(json!({})),
            window: RefCell::new(None),
            generation: Cell::new(0),
            remote_open: Cell::new(false),
            view_pending: Cell::new(false),
            refresh_needed: Cell::new(false),
            pending_edit: Cell::new(None),
            shortcut_ok: Cell::new(true),
            shortcut_changed: RefCell::new(None),
            shortcut_check: RefCell::new(None),
            placement: Cell::new(None),
            received_focus: Cell::new(false),
            source_window: Cell::new(0),
            timer: Timer::default(),
        })
    }

    pub(crate) fn load_settings(&self) {
        self.rpc
            .send(PREFERENCES, json!({"command":"picker-settings"}));
    }

    pub(crate) fn shortcut(&self) -> String {
        self.settings.borrow()["hotkey"]
            .as_str()
            .unwrap_or_default()
            .into()
    }

    pub(crate) fn on_shortcut_changed(&self, changed: impl Fn() + 'static) {
        self.shortcut_changed.replace(Some(Box::new(changed)));
    }

    pub(crate) fn on_shortcut_check(
        &self,
        check: impl Fn(&str) -> Result<(), &'static str> + 'static,
    ) {
        self.shortcut_check.replace(Some(Box::new(check)));
    }

    pub(crate) fn shortcut_available(&self, available: bool) {
        self.shortcut_ok.set(available);
        if let Some(ui) = self.ui() {
            ui.set_shortcut_conflict(!available);
        }
    }

    fn ensure_window(self: &Rc<Self>) -> Option<EffectPicker> {
        if let Some(window) = self.window.borrow().as_ref() {
            return Some(window.clone_strong());
        }
        let ui = EffectPicker::new().ok()?;
        let state = Rc::downgrade(self);
        ui.on_refresh(move || {
            if let Some(picker) = state.upgrade() {
                picker.pending_edit.set(None);
                picker.refresh();
            }
        });
        let state = Rc::downgrade(self);
        ui.on_save_preference(move |key| {
            if let Some(picker) = state.upgrade() {
                picker.save_preference(key.as_str());
            }
        });
        let state = Rc::downgrade(self);
        ui.on_dismiss(move || {
            if let Some(picker) = state.upgrade() {
                picker.close();
            }
        });
        let state = Rc::downgrade(self);
        ui.on_capture_hotkey(move |hotkey| {
            if let Some(picker) = state.upgrade() {
                picker.capture_hotkey(hotkey.as_str());
            }
        });
        let state = Rc::downgrade(self);
        ui.on_placement_changed(move || {
            if let Some(picker) = state.upgrade()
                && let Some(ui) = picker.ui().filter(|ui| ui.window().is_visible())
            {
                picker.place(&ui);
            }
        });
        ui.on_record_hotkey(|key, ctrl, alt, shift, win| {
            shortcut_from_key(key.as_str(), ctrl, alt, shift, win)
                .unwrap_or_default()
                .into()
        });
        let state = Rc::downgrade(self);
        ui.on_favorite(move |id| {
            if let Some(picker) = state.upgrade() {
                picker.favorite(id.as_str());
            }
        });
        let state = Rc::downgrade(self);
        ui.on_add_current_effect(move || {
            if let Some(picker) = state.upgrade() {
                picker.edit(SelectionEdit::AddCurrent);
            }
        });
        let state = Rc::downgrade(self);
        ui.on_add_effect(move |id| {
            if let Some(picker) = state.upgrade() {
                picker.edit(SelectionEdit::AddEffect(id));
            }
        });
        let state = Rc::downgrade(self);
        ui.on_remove_effect(move |index| {
            if let Some(picker) = state.upgrade()
                && index >= 0
            {
                picker.edit(SelectionEdit::RemoveEffect(index));
            }
        });
        let state = Rc::downgrade(self);
        ui.window().on_close_requested(move || {
            if let Some(picker) = state.upgrade() {
                picker.close();
            }
            CloseRequestResponse::HideWindow
        });
        self.window.replace(Some(ui.clone_strong()));
        Some(ui)
    }

    fn ui(&self) -> Option<EffectPicker> {
        self.window
            .borrow()
            .as_ref()
            .map(ComponentHandle::clone_strong)
    }

    pub(crate) fn open(self: &Rc<Self>, appearance: &Theme) {
        if self.ui().is_some_and(|ui| ui.get_busy()) {
            return;
        }
        self.close();
        let Some(ui) = self.ensure_window() else {
            return;
        };
        self.placement.set(platform::PickerPlacement::at_cursor());
        self.source_window.set(platform::current_foreground());
        self.use_font(&ui, appearance);
        self.load_controls(&ui);
        ui.set_settings_only(false);
        ui.set_showing_settings(false);
        ui.set_error(false);
        ui.set_busy(true);
        ui.set_status("正在读取当前 AE 的效果和选中图层…".into());
        self.remote_open.set(true);
        if self.send("open", json!({"command":"picker-open"})) {
            let state = Rc::downgrade(self);
            self.timer
                .start(TimerMode::Repeated, Duration::from_millis(125), move || {
                    if let Some(picker) = state.upgrade()
                        && picker.ui().is_some_and(|ui| ui.get_busy())
                    {
                        picker.refresh();
                    }
                });
        } else {
            self.close();
        }
    }

    pub(crate) fn show_settings(self: &Rc<Self>, appearance: &Theme) {
        if self.ui().is_some_and(|ui| ui.get_busy()) {
            return;
        }
        self.close();
        let Some(ui) = self.ensure_window() else {
            return;
        };
        self.placement.set(platform::PickerPlacement::at_cursor());
        self.use_font(&ui, appearance);
        self.load_controls(&ui);
        ui.set_settings_only(true);
        ui.set_showing_settings(true);
        ui.set_shortcut_conflict(!self.shortcut_ok.get());
        self.show(&ui);
    }

    pub(crate) fn close(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.timer.stop();
        if self.remote_open.replace(false) {
            self.send("dismiss", json!({"command":"picker-dismiss"}));
        }
        self.view_pending.set(false);
        self.refresh_needed.set(false);
        self.pending_edit.set(None);
        self.received_focus.set(false);
        let source = self.source_window.replace(0);
        self.placement.set(None);
        if let Some(ui) = self.ui() {
            let owned_focus = ui.window().is_visible()
                && platform::window_id(ui.window()) == platform::current_foreground();
            let _ = ui.hide();
            ui.invoke_reset_session();
            ui.set_busy(false);
            ui.set_saving_hotkey(false);
            ui.set_settings_error("".into());
            ui.set_status("".into());
            ui.set_error(false);
            ui.set_can_apply(false);
            ui.set_layer_mode(false);
            ui.set_rows(ModelRc::default());
            ui.set_section_count(0);
            ui.set_current_index(-1);
            if owned_focus {
                platform::restore_foreground(source);
            }
        }
    }

    pub(crate) fn foreground_changed(&self) {
        let Some(ui) = self.ui().filter(|ui| ui.window().is_visible()) else {
            return;
        };
        let foreground = platform::current_foreground();
        if platform::window_id(ui.window()) == foreground {
            self.received_focus.set(true);
        } else if self.received_focus.get() && !ui.get_busy() {
            self.close();
        } else if ui.get_busy() && self.source_window.get() != foreground {
            // The AE script bridge may focus its editor while it loads or writes effects.
            // A different foreground window means the user has left the picker.
            self.close();
        }
    }

    fn use_font(&self, ui: &EffectPicker, appearance: &Theme) {
        ui.set_ui_font(appearance.get_font_family());
        ui.set_ui_font_scale(appearance.get_font_scale());
    }

    fn place(&self, ui: &EffectPicker) {
        if let Some(anchor) = self.placement.get() {
            let (width, available) = anchor.place(ui.window(), ui.get_minimum_popup_height());
            ui.set_window_width(width);
            ui.set_available_height(available);
        }
    }

    fn show(&self, ui: &EffectPicker) {
        self.place(ui);
        if ui.show().is_ok() {
            ui.window()
                .with_winit_window(|window| window.set_skip_taskbar(true));
            self.place(ui);
            platform::focus_window(ui.window());
            ui.invoke_focus_initial();
        }
    }

    fn load_controls(&self, ui: &EffectPicker) {
        let saved = self.settings.borrow();
        ui.set_hotkey(saved["hotkey"].as_str().unwrap_or("Ctrl+Alt+Space").into());
        ui.set_selected_only(saved["selectedOnly"] == true);
        ui.set_favorites_only(saved["favoritesOnly"] == true);
        ui.set_english_first(saved["englishFirst"] == true);
        ui.set_theme_mode(saved["themeMode"].as_str().unwrap_or("dark").into());
        ui.set_accent_key(saved["accentKey"].as_str().unwrap_or("blue").into());
    }

    fn capture_hotkey(&self, hotkey: &str) {
        let Some(ui) = self.ui() else { return };
        if ui.get_hotkey() == hotkey && self.shortcut_ok.get() {
            ui.invoke_stop_recording();
            return;
        }
        if let Some(check) = self.shortcut_check.borrow().as_ref()
            && let Err(error) = check(hotkey)
        {
            ui.set_hotkey_error(error.into());
            return;
        }
        if self.save("save-hotkey", "hotkey", json!(hotkey)) {
            ui.set_saving_hotkey(true);
        }
    }

    fn save_preference(&self, key: &str) {
        let Some(ui) = self.ui() else { return };
        let value = match key {
            "selectedOnly" => json!(ui.get_selected_only()),
            "favoritesOnly" => json!(ui.get_favorites_only()),
            "englishFirst" => json!(ui.get_english_first()),
            "themeMode" => json!(ui.get_theme_mode().as_str()),
            "accentKey" => json!(ui.get_accent_key().as_str()),
            _ => return,
        };
        ui.set_settings_error("".into());
        self.save(&format!("save-{key}"), key, value);
    }

    fn save(&self, tag: &str, key: &str, value: Value) -> bool {
        self.send(
            tag,
            json!({"command":"picker-save-settings","settings":{(key):value}}),
        )
    }

    fn favorite(&self, id: &str) {
        self.send(
            "favorite",
            json!({"command":"picker-toggle-favorite","id":id}),
        );
    }

    fn send(&self, suffix: &str, request: Value) -> bool {
        self.rpc.send(
            &format!("picker/{}/{suffix}", self.generation.get()),
            request,
        )
    }

    fn edit(&self, edit: SelectionEdit) {
        let Some(ui) = self.ui() else { return };
        if !self.remote_open.get()
            || !ui.window().is_visible()
            || ui.get_showing_settings()
            || !ui.get_can_apply()
            || ui.get_busy()
        {
            return;
        }
        if self.view_pending.get() {
            self.pending_edit.set(Some(edit));
            return;
        }
        let rows = ui.get_rows();
        let (operation, command) = match edit {
            SelectionEdit::AddCurrent if !ui.get_layer_mode() => {
                let Some(row) = usize::try_from(ui.get_current_index())
                    .ok()
                    .and_then(|index| rows.row_data(index))
                else {
                    return;
                };
                (
                    "picker-add",
                    json!({"command":"picker-add","id":row.match_id.as_str()}),
                )
            }
            SelectionEdit::AddEffect(id)
                if !ui.get_layer_mode() && rows.iter().any(|row| row.match_id == id) =>
            {
                (
                    "picker-add",
                    json!({"command":"picker-add","id":id.as_str()}),
                )
            }
            SelectionEdit::RemoveEffect(index)
                if ui.get_layer_mode() && rows.iter().any(|row| row.instance == index) =>
            {
                (
                    "picker-remove",
                    json!({"command":"picker-remove","index":index}),
                )
            }
            _ => return,
        };
        if self.send(operation, command) {
            ui.set_busy(true);
        }
    }

    fn refresh(&self) {
        let Some(ui) = self.ui() else { return };
        if !self.remote_open.get() {
            return;
        }
        if self.view_pending.replace(true) {
            self.refresh_needed.set(true);
            return;
        }
        let request = json!({
            "command": "picker-view-preferred",
            "query": ui.get_query().as_str(),
            "layer": ui.get_layer_mode(),
        });
        if !self.send("view", request) {
            self.view_pending.set(false);
        }
    }

    pub(crate) fn reply(&self, tag: &str, result: Result<Value, String>) {
        if tag == PREFERENCES {
            if let Ok(preferences) = result {
                self.apply_preferences(preferences);
                if let Some(ui) = self.ui() {
                    self.load_controls(&ui);
                }
            }
            return;
        }
        let Some((generation, handle)) = tag
            .strip_prefix("picker/")
            .and_then(|tag| tag.split_once('/'))
        else {
            return;
        };
        if (handle.starts_with("save-") || handle == "favorite")
            && let Ok(preferences) = &result
        {
            self.apply_preferences(preferences.clone());
        }
        if generation.parse::<u64>().ok() != Some(self.generation.get()) || handle == "dismiss" {
            return;
        }
        let Some(ui) = self.ui() else { return };
        if handle == "view" {
            self.view_pending.set(false);
        }
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                if handle == "view" {
                    self.pending_edit.set(None);
                }
                if handle == "save-hotkey" {
                    ui.set_saving_hotkey(false);
                    ui.set_hotkey_error(error.into());
                    return;
                }
                if let Some(key) = handle.strip_prefix("save-") {
                    let saved = self.settings.borrow();
                    match key {
                        "selectedOnly" => ui.set_selected_only(saved[key] == true),
                        "favoritesOnly" => ui.set_favorites_only(saved[key] == true),
                        "englishFirst" => ui.set_english_first(saved[key] == true),
                        "themeMode" => ui.set_theme_mode(value_string(&saved, key).into()),
                        "accentKey" => ui.set_accent_key(value_string(&saved, key).into()),
                        _ => {}
                    }
                    if ui.get_showing_settings() {
                        ui.set_settings_error(error.into());
                        return;
                    }
                }
                ui.set_status(error.into());
                ui.set_error(true);
                ui.set_busy(false);
                if !ui.window().is_visible() {
                    self.show(&ui);
                }
                return;
            }
        };
        if handle == "save-hotkey" {
            ui.set_hotkey(value_string(&data, "hotkey").into());
            ui.set_saving_hotkey(false);
            ui.invoke_stop_recording();
            self.shortcut_available(true);
            return;
        }
        if handle == "open" {
            self.show(&ui);
        }
        if matches!(
            handle,
            "save-themeMode" | "save-accentKey" | "save-englishFirst"
        ) {
            return;
        }
        if handle != "view" {
            self.refresh();
            return;
        }
        if data["applied"].is_string() {
            self.close();
            return;
        }
        ui.set_busy(data["busy"] == true);
        ui.set_can_apply(data["canApply"] == true);
        ui.set_error(data["error"] == true);
        ui.set_status(value_string(&data, "status").into());
        if self.refresh_needed.replace(false) {
            self.refresh();
        } else {
            let mut previous = "";
            let mut sections = 0;
            let rows: Vec<_> = data["results"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| {
                    let group = value_string(row, "group");
                    let mut item = picker_row(row);
                    if previous == group {
                        item.group = "".into();
                    } else if !group.is_empty() {
                        sections += 1;
                    }
                    previous = group;
                    item
                })
                .collect();
            let model = ui.get_rows();
            if model.row_count() != rows.len() || model.iter().ne(rows.iter().cloned()) {
                if ui.get_layer_mode() && rows.is_empty() {
                    // The last row can disappear while the layer list owns keyboard focus.
                    ui.invoke_restore_search_focus();
                }
                ui.set_current_index(if rows.is_empty() || ui.get_layer_mode() {
                    -1
                } else {
                    ui.get_current_index().clamp(0, rows.len() as i32 - 1)
                });
                ui.set_section_count(sections);
                ui.set_rows(ModelRc::new(VecModel::from(rows)));
            }
            // Resolve Enter against the current result and recheck explicit rows after the last view.
            if let Some(edit) = self.pending_edit.take() {
                self.edit(edit);
            }
        }
        if !ui.get_busy()
            && ui.window().is_visible()
            && self.received_focus.get()
            && platform::current_foreground() == self.source_window.get()
        {
            platform::focus_window(ui.window());
        }
    }

    fn apply_preferences(&self, preferences: Value) {
        let previous = self.settings.replace(preferences);
        if self.settings.borrow()["hotkey"] != previous["hotkey"]
            && let Some(changed) = self.shortcut_changed.borrow().as_ref()
        {
            changed();
        }
    }
}

fn shortcut_from_key(key: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> Option<String> {
    let mut chars = key.chars();
    let key = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let first_function = char::from(Key::F1) as u32;
    let last_function = char::from(Key::F24) as u32;
    let key_name = match key {
        key if key.is_ascii_alphanumeric() => key.to_ascii_uppercase().to_string(),
        key if (first_function..=last_function).contains(&(key as u32)) => {
            format!("F{}", key as u32 - first_function + 1)
        }
        key => [
            (Key::Space, "Space"),
            (Key::Tab, "Tab"),
            (Key::Backtab, "Tab"),
            (Key::Return, "Enter"),
            (Key::Backspace, "Backspace"),
            (Key::Insert, "Ins"),
            (Key::Delete, "Del"),
            (Key::Home, "Home"),
            (Key::End, "End"),
            (Key::PageUp, "PgUp"),
            (Key::PageDown, "PgDown"),
            (Key::LeftArrow, "Left"),
            (Key::UpArrow, "Up"),
            (Key::RightArrow, "Right"),
            (Key::DownArrow, "Down"),
        ]
        .into_iter()
        .find_map(|(candidate, name)| (char::from(candidate) == key).then_some(name))?
        .into(),
    };
    let mut result = String::new();
    for (pressed, name) in [
        (ctrl, "Ctrl+"),
        (alt, "Alt+"),
        (shift || key == char::from(Key::Backtab), "Shift+"),
        (win, "Win+"),
    ] {
        if pressed {
            result.push_str(name);
        }
    }
    result.push_str(&key_name);
    Some(result)
}

#[cfg(test)]
#[test]
fn picker_routes_keys_to_search_or_layer_list() {
    use slint::{
        LogicalPosition,
        platform::{PointerEventButton, WindowEvent},
    };
    i_slint_backend_testing::init_no_event_loop();
    let ui = EffectPicker::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![
        PickerRow {
            match_id: "first".into(),
            instance: 7,
            ..Default::default()
        },
        PickerRow {
            match_id: "second".into(),
            instance: 9,
            ..Default::default()
        },
    ])));
    ui.set_current_index(0);
    ui.set_can_apply(true);
    let added = Rc::new(Cell::new(0));
    let removed = Rc::new(RefCell::new(Vec::new()));
    let added_by_picker = added.clone();
    ui.on_add_current_effect(move || added_by_picker.set(added_by_picker.get() + 1));
    let removed_by_picker = removed.clone();
    ui.on_remove_effect(move |index| removed_by_picker.borrow_mut().push(index));
    ui.show().unwrap();
    ui.invoke_focus_initial();
    let window = ui.window();
    let press = |key: Key| {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    window.dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    assert_eq!(ui.get_query(), "a");
    press(Key::Backspace);
    assert!(ui.get_query().is_empty());
    press(Key::Return);
    assert_eq!(added.get(), 1);

    ui.set_layer_mode(true);
    ui.set_current_index(-1);
    press(Key::DownArrow);
    assert_eq!(ui.get_current_index(), 0);
    press(Key::DownArrow);
    assert_eq!(ui.get_current_index(), 1);
    press(Key::UpArrow);
    assert_eq!(ui.get_current_index(), 0);
    press(Key::Return);
    window.dispatch_event(WindowEvent::KeyPressRepeated {
        text: Key::Backspace.into(),
    });
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    press(Key::Backspace);
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert!(removed.borrow().is_empty());
    press(Key::Backspace);
    assert_eq!(removed.borrow().as_slice(), [7]);
    ui.invoke_focus_initial();
    window.dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    press(Key::Backspace);
    assert!(ui.get_query().is_empty());
    assert_eq!(removed.borrow().as_slice(), [7]);

    let workbench = crate::Workbench::new().unwrap();
    workbench.global::<crate::Theme>().set_mode("dark".into());
    ui.set_theme_mode("light".into());
    ui.set_accent_key("teal".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert_eq!(ui.global::<crate::Theme>().get_mode(), "light");
    assert_eq!(ui.global::<crate::Theme>().get_accent_key(), "teal");
    assert_eq!(workbench.global::<crate::Theme>().get_mode(), "dark");

    let key: slint::SharedString = Key::F8.into();
    assert_eq!(
        shortcut_from_key(key.as_str(), true, false, false, false).as_deref(),
        Some("Ctrl+F8")
    );

    ui.set_rows(ModelRc::default());
    ui.set_layer_mode(false);
    assert_eq!(ui.get_content_height(), 94.0);
    ui.set_showing_settings(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert_eq!(ui.get_content_height(), 232.0);
    ui.invoke_focus_initial();

    ui.on_record_hotkey(|key, ctrl, alt, shift, win| {
        shortcut_from_key(key.as_str(), ctrl, alt, shift, win)
            .unwrap_or_default()
            .into()
    });
    let hotkeys = Rc::new(RefCell::new(Vec::new()));
    let captured = hotkeys.clone();
    ui.on_capture_hotkey(move |hotkey| captured.borrow_mut().push(hotkey));
    let position = LogicalPosition::new(428.0, 55.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert!(hotkeys.borrow().is_empty());
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Space.into(),
    });
    assert_eq!(hotkeys.borrow().as_slice(), ["Space"]);
    press(Key::Escape);
    assert!(ui.get_showing_settings());
    press(Key::Escape);
    assert!(!ui.get_showing_settings());
}

#[cfg(test)]
#[test]
fn escape_closes_the_picker_after_removing_the_last_layer_result() {
    use slint::platform::WindowEvent;

    i_slint_backend_testing::init_no_event_loop();
    let (rpc, received) = Rpc::record_requests();
    let picker = Picker::new(rpc);
    let ui = picker.ensure_window().unwrap();
    ui.show().unwrap();
    ui.set_layer_mode(true);
    ui.set_query("CC Jaws".into());
    ui.invoke_focus_initial();
    picker.remote_open.set(true);

    let press = |key: Key| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    picker.reply(
        "picker/0/view",
        Ok(json!({"results":[{"instance":7,"zh":"CC Jaws"}],"busy":false,"canApply":true})),
    );
    press(Key::DownArrow);
    assert_eq!(ui.get_current_index(), 0);
    press(Key::Backspace);
    assert_eq!(received(), [json!({"command":"picker-remove","index":7})]);
    picker.reply("picker/0/picker-remove", Ok(json!({})));
    assert_eq!(
        received(),
        [json!({"command":"picker-view-preferred","query":"CC Jaws","layer":true})]
    );
    picker.reply(
        "picker/0/view",
        Ok(json!({"results":[],"busy":false,"canApply":true,"status":"已删除，可在 AE 中撤销"})),
    );
    assert!(ui.window().is_visible());
    assert_eq!(ui.get_rows().row_count(), 0);
    press(Key::Escape);
    assert!(!ui.window().is_visible());
    assert_eq!(received(), [json!({"command":"picker-dismiss"})]);
}

#[cfg(test)]
#[test]
fn picker_keeps_input_until_the_latest_view_and_rechecks_the_row() {
    use slint::{
        LogicalPosition,
        platform::{PointerEventButton, WindowEvent},
    };

    i_slint_backend_testing::init_no_event_loop();
    let (rpc, received) = Rpc::record_requests();
    let picker = Picker::new(rpc);
    let ui = picker.ensure_window().unwrap();
    ui.show().unwrap();
    ui.invoke_focus_initial();
    ui.set_can_apply(true);
    picker.remote_open.set(true);

    let window = ui.window();
    let press = |key: Key| {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    let type_character = |value: &str| {
        window.dispatch_event(WindowEvent::KeyPressed { text: value.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: value.into() });
    };
    let reply = |rows: Value| {
        picker.reply(
            "picker/0/view",
            Ok(json!({"results":rows,"busy":false,"canApply":true})),
        );
    };

    type_character("b");
    type_character("l");
    assert_eq!(
        received(),
        [json!({"command":"picker-view-preferred","query":"b","layer":false})]
    );
    press(Key::Return);
    assert!(received().is_empty());
    reply(json!([{"match":"old-background","en":"Background"}]));
    assert_eq!(
        received(),
        [json!({"command":"picker-view-preferred","query":"bl","layer":false})]
    );
    reply(json!([{"match":"blur","en":"Blur"}]));
    assert_eq!(received(), [json!({"command":"picker-add","id":"blur"})]);

    ui.set_busy(false);
    picker.refresh();
    assert_eq!(received().len(), 1);
    let position = LogicalPosition::new(23.0, 65.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    for _ in 0..2 {
        window.dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    }
    assert!(received().is_empty());
    reply(json!([{"match":"glow","en":"Glow"},{"match":"blur","en":"Blur"}]));
    assert_eq!(received(), [json!({"command":"picker-add","id":"blur"})]);

    ui.set_busy(false);
    picker.refresh();
    assert_eq!(received().len(), 1);
    ui.invoke_add_effect("blur".into());
    reply(json!([{"match":"glow","en":"Glow"}]));
    assert!(received().is_empty());

    ui.set_layer_mode(true);
    picker.refresh();
    assert_eq!(received().len(), 1);
    reply(json!([{"instance":7,"zh":"Blur 2"},{"instance":9,"zh":"Glow"}]));
    ui.invoke_focus_initial();
    press(Key::DownArrow);
    assert_eq!(ui.get_current_index(), 0);
    picker.refresh();
    assert_eq!(received().len(), 1);
    press(Key::Backspace);
    assert!(received().is_empty());
    reply(json!([{"instance":9,"zh":"Glow"},{"instance":7,"zh":"Blur 2"}]));
    assert_eq!(received(), [json!({"command":"picker-remove","index":7})]);
}

fn value_string<'a>(data: &'a Value, key: &str) -> &'a str {
    data[key].as_str().unwrap_or_default()
}

fn picker_row(data: &Value) -> PickerRow {
    PickerRow {
        match_id: value_string(data, "match").into(),
        en: value_string(data, "en").into(),
        zh: value_string(data, "zh").into(),
        detail: value_string(data, "detail").into(),
        group: value_string(data, "group").into(),
        version: value_string(data, "versionLabel").into(),
        favorite: data["favorite"] == true,
        instance: data["instance"]
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .unwrap_or(-1),
    }
}
