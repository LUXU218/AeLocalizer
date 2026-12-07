use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::{Rc, Weak},
    time::Duration,
};

use aelocalizer_shell::{instance, instance::UiLease, profile};
use serde_json::{Value, json};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::{
    CompatibilityIssue, EngineCheck, EngineState, NamesState, PluginRow, SettingsWorkspace, Theme,
    TranslationState, Workbench, WorkbenchApi,
    background::Background,
    pages::{capture, names, panels, settings, translation},
    picker::Picker,
    platform::{self, Desktop, Event},
    rpc::{CONNECTION, Connection, Reply, Rpc},
    settings_window,
};

const GROUPS: &str = "plugins/groups";
const WARMUP: &str = "workbench/state";
const FOREGROUND: &str = "workbench/foreground";
const SCAN_START: &str = "plugins/scan-start";
const SCAN_POLL: &str = "plugins/scan-poll";
const VERSION: &str = "plugins/version";
const SELECTION: &str = "plugins/selection";
const SETTINGS: &str = "workbench/settings";
const BACKGROUND: &str = "workbench/background";
const TICK: &str = "engine/tick";
const ENGINE: &str = "engine/state";
const START: &str = "engine/start";
const STOP: &str = "engine/stop";
const CLOSE: &str = "engine/close";
const CHANNEL: &str = "engine/channel";
const PREFLIGHT: &str = "engine/preflight";
const COMPATIBILITY: &str = "engine/compatibility";
const COMPATIBILITY_ACTION: &str = "engine/compatibility-action";
const ACTION: &str = "engine/action";
const OPEN_ENGINE_LOG: &str = "engine/open-log";
const RESCUE: &str = "engine/rescue";
const HIDE: &str = "engine/hide";
const RESTORE_TIMEOUT: &str = "自动恢复超时，点击查看";

pub(crate) fn run(ui: Workbench, automatic: bool) -> Result<(), String> {
    let root = profile::data_root();
    let Some(mut lease) = instance::acquire_ui(&root, automatic) else {
        if !automatic {
            instance::activate_ui(&root);
        }
        return Ok(());
    };
    let weak_app = Rc::new(RefCell::new(Weak::<App>::new()));
    let handler = weak_app.clone();
    let desktop = Desktop::new(move |event| {
        let handler = handler.borrow().clone();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(app) = handler.upgrade() {
                app.native_event(event);
            }
        });
    })
    .map_err(|error| format!("无法创建工作台系统入口：{error}"))?;
    if !lease.publish_window(desktop.hwnd()) {
        return Err("无法注册工作台窗口".into());
    }
    let handler = weak_app.clone();
    let connection = Connection::start(move |reply| {
        if let Some(app) = handler.borrow().upgrade() {
            app.reply(reply);
        }
    })
    .map_err(|error| error.to_string())?;

    let app = Rc::new(App::new(
        ui,
        connection.rpc.clone(),
        desktop,
        lease,
        automatic,
    ));
    weak_app.replace(Rc::downgrade(&app));
    app.bind();
    app.ui.set_tray_available(true);
    let result = if automatic { Ok(()) } else { app.show_window() }
        .and_then(|_| slint::run_event_loop_until_quit().map_err(|error| error.to_string()));
    let service_result = connection.finish().map_err(|error| error.to_string());
    result.and(service_result)
}

#[derive(Clone, Copy, PartialEq)]
enum ForegroundRequest {
    Idle,
    Pending,
    Superseded,
}

struct App {
    ui: Workbench,
    rpc: Rpc,
    lease: RefCell<UiLease>,
    desktop: RefCell<Desktop>,
    picker: Rc<Picker>,
    settings_workspace: RefCell<Option<SettingsWorkspace>>,
    background: Background,
    groups: RefCell<Vec<PluginRow>>,
    shown_groups: Rc<VecModel<PluginRow>>,
    filter: RefCell<String>,
    version: RefCell<String>,
    versions: RefCell<Vec<String>>,
    automatic: bool,
    startup_visibility_pending: Cell<bool>,
    restored: Cell<bool>,
    foreground_request: Cell<ForegroundRequest>,
    hotkey_eligible: Cell<bool>,
    closing: Cell<bool>,
    close_acknowledged: Cell<bool>,
    scan_waiting: Cell<bool>,
    engine_waiting: Cell<bool>,
    rescue_token: RefCell<String>,
    poll: Timer,
    fast: Timer,
}

impl App {
    fn new(ui: Workbench, rpc: Rpc, desktop: Desktop, lease: UiLease, automatic: bool) -> Self {
        let shown_groups = Rc::new(VecModel::default());
        ui.set_plugins(ModelRc::from(shown_groups.clone()));
        let picker = Picker::new(rpc.clone());
        Self {
            ui,
            rpc,
            lease: RefCell::new(lease),
            desktop: RefCell::new(desktop),
            picker,
            settings_workspace: RefCell::new(None),
            background: Background::default(),
            groups: RefCell::new(Vec::new()),
            shown_groups,
            filter: RefCell::new(String::new()),
            version: RefCell::new(String::new()),
            versions: RefCell::new(Vec::new()),
            automatic,
            startup_visibility_pending: Cell::new(automatic),
            restored: Cell::new(false),
            foreground_request: Cell::new(ForegroundRequest::Idle),
            hotkey_eligible: Cell::new(false),
            closing: Cell::new(false),
            close_acknowledged: Cell::new(false),
            scan_waiting: Cell::new(false),
            engine_waiting: Cell::new(false),
            rescue_token: RefCell::new(String::new()),
            poll: Timer::default(),
            fast: Timer::default(),
        }
    }

    fn bind(self: &Rc<Self>) {
        capture::bind(&self.ui, &self.rpc);
        names::bind(&self.ui, &self.rpc);
        panels::bind(&self.ui, &self.rpc);
        settings::bind(&self.ui, &self.rpc);
        translation::bind(&self.ui, &self.rpc);
        let app = Rc::downgrade(self);
        self.ui.global::<NamesState>().on_send_ai(move || {
            if let Some(app) = app.upgrade() {
                let selected = names::selected_names();
                if !selected.is_empty() {
                    let translation = app.ui.global::<TranslationState>();
                    translation.set_selected_names(ModelRc::new(VecModel::from(selected)));
                    app.ui.set_route(0);
                    app.refresh_route(0);
                    translation.invoke_action("translate-selected".into());
                }
            }
        });
        let app = Rc::downgrade(self);
        self.ui.on_navigate(move |route| {
            if let Some(app) = app.upgrade()
                && app.ui.get_service_ready()
            {
                app.refresh_route(route);
            }
        });
        let app = Rc::downgrade(self);
        self.ui.on_search_plugins(move |query| {
            if let Some(app) = app.upgrade() {
                app.filter.replace(query.trim().to_lowercase());
                app.refresh_groups();
            }
        });
        let rpc = self.rpc.clone();
        self.ui.on_toggle_plugin(move |id| {
            rpc.send(
                SELECTION,
                json!({"command":"plugin-selection","action":"toggle","id":id.as_str()}),
            );
        });
        let rpc = self.rpc.clone();
        self.ui.on_select_plugins(move |select| {
            let action = if select {
                "select-third-party"
            } else {
                "clear"
            };
            rpc.send(
                SELECTION,
                json!({"command":"plugin-selection","action":action}),
            );
        });
        let rpc = self.rpc.clone();
        self.ui.on_choose_version(move |version| {
            rpc.send(
                VERSION,
                json!({"command":"set-plugin-version","version":version.as_str()}),
            );
        });
        let app = Rc::downgrade(self);
        self.ui.on_scan_plugins(move || {
            if let Some(app) = app.upgrade() {
                app.start_scan();
            }
        });
        let app = Rc::downgrade(self);
        self.ui.on_start_engine(move || {
            if let Some(app) = app.upgrade() {
                if app.send(START, "engine-start-async") {
                    app.ui.set_engine_busy(true);
                }
            }
        });
        let app = Rc::downgrade(self);
        self.ui.on_stop_engine(move || {
            if let Some(app) = app.upgrade() {
                app.send(STOP, "engine-stop-async");
            }
        });
        let rpc = self.rpc.clone();
        self.ui.on_channel_toggle(move |kind, on| {
            rpc.send(
                CHANNEL,
                json!({"command":"set-channel-auto","kind":kind.as_str(),"on":on}),
            );
        });
        let app = Rc::downgrade(self);
        self.ui.on_engine_action(move |command| {
            if let Some(app) = app.upgrade() {
                if command == "open-engine-log" {
                    app.rpc.send(
                        OPEN_ENGINE_LOG,
                        json!({
                            "command": "resource-path", "resource": "engine-log",
                        }),
                    );
                } else {
                    app.send(ACTION, command.as_str());
                }
            }
        });
        let app = Rc::downgrade(self);
        self.ui
            .global::<EngineState>()
            .on_set_compatibility(move |vendor, path, enabled| {
                if let Some(app) = app.upgrade() {
                    let state = app.ui.global::<EngineState>();
                    if !state.get_compatibility_busy() && app.rpc.send(
                    COMPATIBILITY_ACTION,
                    json!({
                        "command": "set-compat-vendor-enabled",
                        "vendor": vendor.as_str(), "path": path.as_str(), "enabled": enabled,
                    }),
                ) {
                    state.set_compatibility_busy(true);
                }
                }
            });
        let app = Rc::downgrade(self);
        self.ui.on_confirm_rescue(move || {
            if let Some(app) = app.upgrade()
                && !app.rescue_token.borrow().is_empty()
            {
                let token = app.rescue_token.take();
                app.rpc.send(
                    RESCUE,
                    json!({"command":"engine-stop-all","targetToken":token}),
                );
            }
        });
        let rpc = self.rpc.clone();
        self.ui.on_hide_workbench(move || {
            rpc.send(HIDE, json!({"command":"remember-background"}));
        });
        let app = Rc::downgrade(self);
        self.ui.on_picker_settings(move || {
            if let Some(app) = app.upgrade()
                && app.ui.get_service_ready()
            {
                app.picker.show_settings(&app.ui.global::<Theme>());
            }
        });
        let app = Rc::downgrade(self);
        self.picker.on_shortcut_changed(move || {
            if let Some(app) = app.upgrade() {
                app.sync_hotkey();
            }
        });
        let app = Rc::downgrade(self);
        self.picker.on_shortcut_check(move |shortcut| {
            app.upgrade()
                .ok_or("工作台已关闭")?
                .desktop
                .borrow()
                .test_hotkey(shortcut)
        });
        let app = Rc::downgrade(self);
        self.ui.on_dismiss_notice(move || {
            if let Some(app) = app.upgrade() {
                app.notice("", false);
            }
        });
        let ui = self.ui.as_weak();
        self.ui.on_drag_workbench(move || {
            if let Some(ui) = ui.upgrade() {
                let _ = ui.window().with_winit_window(|window| window.drag_window());
            }
        });
        let ui = self.ui.as_weak();
        self.ui.on_minimize_workbench(move || {
            if let Some(ui) = ui.upgrade() {
                ui.window().set_minimized(true);
            }
        });
        let ui = self.ui.as_weak();
        self.ui.on_maximize_workbench(move || {
            if let Some(ui) = ui.upgrade() {
                let window = ui.window();
                window.set_maximized(!window.is_maximized());
            }
        });
        let app = Rc::downgrade(self);
        self.ui.on_close_workbench(move || {
            if let Some(app) = app.upgrade() {
                app.close();
            }
        });
        let app = Rc::downgrade(self);
        self.ui.window().on_close_requested(move || {
            if let Some(app) = app.upgrade() {
                app.close();
            }
            CloseRequestResponse::KeepWindowShown
        });
        let app = Rc::downgrade(self);
        self.ui
            .global::<WorkbenchApi>()
            .on_request(move |tag, request| {
                if let Some(app) = app.upgrade() {
                    match serde_json::from_str(request.as_str()) {
                        Ok(request) => {
                            app.rpc.send(tag.as_str(), request);
                        }
                        Err(_) => app.notice("无法读取工作台命令", true),
                    };
                }
            });
        let app = Rc::downgrade(self);
        self.ui
            .global::<WorkbenchApi>()
            .on_pick_file(move |tag, save, title, filter| {
                if let Some(app) = app.upgrade() {
                    let api = app.ui.global::<WorkbenchApi>();
                    api.set_file_tag("".into());
                    let path = if tag == "panels/folder" {
                        platform::choose_directory(app.ui.window(), title.as_str())
                    } else {
                        platform::choose_file(
                            app.ui.window(),
                            save,
                            title.as_str(),
                            filter.as_str(),
                        )
                    }
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                    api.set_file_path(path.into());
                    api.set_file_tag(tag);
                }
            });
        let app = Rc::downgrade(self);
        self.poll.start(
            TimerMode::Repeated,
            Duration::from_millis(2500),
            move || {
                if let Some(app) = app.upgrade() {
                    app.request_tick(TICK, "workbench-poll");
                }
            },
        );
    }

    fn sync_fast_timer(self: &Rc<Self>) {
        let active = self.ui.get_service_ready()
            && (self.ui.get_scanning() || self.ui.get_engine_busy() || self.closing.get());
        if !active {
            self.fast.stop();
        } else if !self.fast.running() {
            let app = Rc::downgrade(self);
            self.fast
                .start(TimerMode::Repeated, Duration::from_millis(100), move || {
                    if let Some(app) = app.upgrade() {
                        if app.ui.get_scanning()
                            && !app.scan_waiting.replace(true)
                            && !app.send(SCAN_POLL, "poll-plugin-scan")
                        {
                            app.scan_waiting.set(false);
                        }
                        if app.ui.get_engine_busy() || app.closing.get() {
                            app.request_tick(ENGINE, "engine-state");
                        }
                    }
                });
        }
    }

    fn send(&self, tag: &str, command: &str) -> bool {
        self.rpc.send(tag, json!({"command": command}))
    }

    fn request_tick(&self, tag: &str, command: &str) {
        if self.ui.get_service_ready()
            && !self.engine_waiting.replace(true)
            && !self.send(tag, command)
        {
            self.engine_waiting.set(false);
        }
    }

    fn start_scan(self: &Rc<Self>) {
        let version = self.version.borrow();
        if version.is_empty() {
            return;
        }
        if self.rpc.send(
            SCAN_START,
            json!({"command":"start-plugin-scan","version":version.as_str()}),
        ) {
            self.ui.set_scanning(true);
            self.sync_fast_timer();
        }
    }

    fn reply(self: &Rc<Self>, reply: Reply) {
        let tag = reply.tag.as_str();
        if tag == FOREGROUND {
            let previous = self.foreground_request.replace(ForegroundRequest::Idle);
            if previous == ForegroundRequest::Superseded {
                self.request_foreground();
            } else {
                self.hotkey_eligible
                    .set(reply.result.is_ok_and(|value| value["eligible"] == true));
                self.sync_hotkey();
            }
            return;
        }
        if tag == ENGINE || tag == TICK {
            self.engine_waiting.set(false);
        }
        if tag == SCAN_POLL {
            self.scan_waiting.set(false);
        }
        if tag.starts_with("picker/") {
            self.picker.reply(tag, reply.result);
            return;
        }
        let data = match reply.result {
            Ok(data) => data,
            Err(error) => {
                if matches!(tag, SCAN_START | SCAN_POLL) {
                    self.ui.set_scanning(false);
                }
                if matches!(tag, START | STOP | CLOSE) {
                    self.ui.set_engine_busy(false);
                }
                if tag == COMPATIBILITY_ACTION {
                    self.ui
                        .global::<EngineState>()
                        .set_compatibility_busy(false);
                    self.send(COMPATIBILITY, "compat-issues");
                }
                if tag == CONNECTION {
                    self.ui.set_service_ready(false);
                    self.ui.set_scanning(false);
                    self.ui.set_engine_busy(false);
                    self.picker.close();
                    self.sync_hotkey();
                    if self.closing.get() {
                        self.quit();
                    }
                }
                if matches!(tag, CONNECTION | WARMUP) {
                    self.resolve_startup_visibility(false);
                }
                if tag == CLOSE {
                    self.closing.set(false);
                }
                if tag.starts_with("capture/") {
                    capture::error(&self.ui, tag, &error);
                } else if tag.starts_with("names/") || tag.starts_with("dictionary/") {
                    names::error(&self.ui, tag, &error);
                } else if tag.starts_with("panels/") {
                    panels::error(&self.ui, tag, &error);
                } else if tag.starts_with("settings/") {
                    settings::error(&self.ui, tag, &error);
                } else if tag.starts_with("translation/") {
                    translation::error(&self.ui, tag, &error);
                }
                self.notice(&error, true);
                self.sync_fast_timer();
                return;
            }
        };
        match tag {
            CONNECTION => {
                self.rpc.send(
                    WARMUP,
                    json!({
                        "command": "workbench-startup", "automatic": self.automatic,
                    }),
                );
            }
            WARMUP => {
                self.resolve_startup_visibility(data["restoreInBackground"] == true);
                self.picker.load_settings();
                self.ui.set_service_ready(true);
                self.request_foreground();
                self.set_groups(&data, true);
                self.ui.set_scanning(data["scanPending"] == true);
                if let Some(error) = data["scanError"].as_str() {
                    self.notice(error, true);
                }
                self.send(SETTINGS, "settings-ui");
                self.send(BACKGROUND, "wallpaper-state");
                self.request_tick(TICK, "workbench-poll");
                self.refresh_route(self.ui.get_route());
            }
            GROUPS | VERSION => {
                if tag == VERSION && self.version.borrow().as_str() != string(&data, "aeVersion") {
                    self.ui.set_scanning(false);
                }
                self.set_groups(&data, true);
                if self.ui.get_route() == 2 {
                    self.send(PREFLIGHT, "preflight");
                }
                if tag == VERSION && self.ui.get_route() == 1 {
                    names::refresh(&self.ui, &self.rpc);
                }
            }
            SELECTION => {
                self.set_groups(
                    &data,
                    data["groups"]
                        .as_array()
                        .is_none_or(|groups| groups.len() != 1),
                );
                if self.ui.get_route() == 0
                    && self.ui.global::<TranslationState>().get_draft().row_count() > 0
                {
                    translation::poll_draft(&self.rpc);
                }
            }
            SCAN_POLL if data["pending"] != true => {
                self.ui.set_scanning(false);
                if data.get("groups").is_some() {
                    self.set_groups(&data, true);
                    if self.ui.get_route() == 1 {
                        names::refresh(&self.ui, &self.rpc);
                    }
                    if self.ui.get_route() == 2 {
                        self.send(PREFLIGHT, "preflight");
                    }
                }
                self.apply_engine(&data["engine"]);
            }
            SETTINGS => {
                self.apply_settings(&data);
                settings::reply(&self.ui, &self.rpc, tag, data);
                self.sync_settings_workspace();
            }
            BACKGROUND => {
                self.background.apply(&self.ui, &data);
                settings::reply(&self.ui, &self.rpc, tag, data);
                self.sync_settings_workspace();
            }
            TICK => {
                self.apply_host(&data["host"]);
                self.apply_engine(&data["engine"]);
                capture::observe_auto(&self.ui, &data["capture"]);
            }
            ENGINE | START | STOP | CLOSE | CHANNEL | RESCUE => {
                if tag == CLOSE {
                    self.close_acknowledged.set(true);
                }
                self.apply_engine(&data);
                if tag == CHANNEL {
                    self.send(GROUPS, "plugin-groups");
                }
            }
            ACTION => {
                let confirmation = string(&data, "targetToken");
                if !confirmation.is_empty() {
                    self.rescue_token.replace(confirmation.into());
                    self.ui.set_confirmation(string(&data, "message").into());
                } else {
                    let message = string(&data, "message");
                    if !message.is_empty() {
                        self.notice(message, false);
                    }
                    if data.get("session").is_some() {
                        self.apply_engine(&data);
                    }
                    self.send(GROUPS, "plugin-groups");
                    self.request_tick(ENGINE, "engine-state");
                }
            }
            PREFLIGHT => {
                let checks = data["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["ok"] != true || item["warn"] == true)
                    .map(|item| {
                        let title = string(item, "label");
                        let action = match string(item, "action") {
                            action @ ("engine-retrust" | "engine-fixer-install") => action,
                            _ if title == "已勾选插件" && item["ok"] == false => {
                                "engine-enable-third-party"
                            }
                            _ => "",
                        };
                        EngineCheck {
                            title: title.into(),
                            detail: string(item, "detail").into(),
                            warning: item["ok"] == true,
                            action: action.into(),
                        }
                    })
                    .collect::<Vec<_>>();
                self.ui
                    .global::<EngineState>()
                    .set_checks(ModelRc::new(VecModel::from(checks)));
            }
            COMPATIBILITY => {
                let items = data["items"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let issues = items
                    .iter()
                    .map(|item| {
                        let vendor = string(item, "vendor");
                        let path = string(item, "path");
                        let repeated = items
                            .iter()
                            .filter(|row| string(row, "vendor") == vendor)
                            .nth(1)
                            .is_some();
                        let directory = if repeated {
                            Path::new(path)
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or(path)
                        } else {
                            ""
                        };
                        CompatibilityIssue {
                            vendor: vendor.into(),
                            path: path.into(),
                            directory: directory.into(),
                            reason: string(item, "reason").into(),
                            disabled: item["disabled"] == true,
                        }
                    })
                    .collect::<Vec<_>>();
                self.ui
                    .global::<EngineState>()
                    .set_compatibility(ModelRc::new(VecModel::from(issues)));
            }
            COMPATIBILITY_ACTION => {
                self.ui
                    .global::<EngineState>()
                    .set_compatibility_busy(false);
                self.notice(string(&data, "message"), false);
                self.send(COMPATIBILITY, "compat-issues");
            }
            OPEN_ENGINE_LOG => {
                if let Err(error) = platform::open_text_file(Path::new(string(&data, "path"))) {
                    self.notice(&error.to_string(), true);
                }
            }
            HIDE => {
                if self.desktop.borrow_mut().show_tray() {
                    let _ = self.ui.hide();
                    self.background.set_visible(false);
                } else {
                    self.notice("当前桌面没有可用的系统托盘", true);
                }
            }
            _ => self.page_reply(tag, data),
        }
        self.sync_fast_timer();
    }

    fn refresh_route(&self, route: i32) {
        match route {
            0 => translation::refresh(&self.ui, &self.rpc),
            1 => names::refresh(&self.ui, &self.rpc),
            2 => {
                self.send(PREFLIGHT, "preflight");
                self.send(COMPATIBILITY, "compat-issues");
            }
            3 => capture::refresh(&self.ui, &self.rpc),
            4 => settings::refresh(&self.ui, &self.rpc),
            5 => panels::refresh(&self.ui, &self.rpc),
            _ => {}
        }
    }

    fn page_reply(self: &Rc<Self>, tag: &str, data: Value) {
        if tag.starts_with("translation/") {
            translation::reply(&self.ui, &self.rpc, tag, data);
        } else if tag.starts_with("capture/") {
            capture::reply(&self.ui, &self.rpc, tag, data);
        } else if tag.starts_with("names/") || tag.starts_with("dictionary/") {
            names::reply(&self.ui, &self.rpc, tag, data);
        } else if tag.starts_with("panels/") {
            panels::reply(&self.ui, &self.rpc, tag, data);
        } else if tag.starts_with("settings/") {
            if data.get("appearance").is_some() || data.get("update").is_some() {
                self.apply_settings(&data);
            }
            if data.get("kind").is_some() {
                self.background.apply(&self.ui, &data);
            }
            if data["update"]["exitReady"] == true {
                self.close();
            }
            settings::reply(&self.ui, &self.rpc, tag, data);
            self.sync_settings_workspace();
        }
    }

    fn apply_settings(&self, data: &Value) {
        let appearance = &data["appearance"];
        if appearance.is_object() {
            let theme = self.ui.global::<Theme>();
            let mode = string(appearance, "theme");
            self.ui.invoke_apply_theme(mode.into());
            theme.set_accent_key(string(appearance, "accent").into());
            theme.set_density(string(appearance, "density").into());
            theme.set_font_scale(string(appearance, "fontScale").into());
            let font = string(appearance, "uiFont");
            theme.set_font_family(
                if font.is_empty() {
                    "Microsoft YaHei UI"
                } else {
                    font
                }
                .into(),
            );
            theme.set_reduce_motion(appearance["reduceMotion"] == true);
            theme.set_plate(appearance["plate"].as_f64().unwrap_or(0.85) as f32);
            let color = settings::color_rgb(string(appearance, "textColor"))
                .map(|rgb| {
                    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
                })
                .unwrap_or_default();
            theme.set_text_custom(color);
        }
        if let Some(version) = data["version"].as_str() {
            self.ui.set_app_version(version.into());
        }
    }

    fn set_groups(&self, data: &Value, full: bool) {
        let changes = data["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .map(plugin_row);
        if full {
            self.groups.replace(changes.collect());
        } else {
            let mut groups = self.groups.borrow_mut();
            for row in changes {
                if let Some(stored) = groups.iter_mut().find(|stored| stored.id == row.id) {
                    *stored = row;
                }
            }
        }
        self.ui.set_scanned(data["scanned"] == true);
        self.ui.set_selected_count(integer(data, "selectedCount"));
        self.ui.set_selected_files(integer(data, "selectedFiles"));
        if let Some(installs) = data["installs"].as_array() {
            let versions: Vec<_> = installs
                .iter()
                .map(|install| string(install, "version").to_owned())
                .collect();
            if versions != *self.versions.borrow() {
                self.ui.set_versions(ModelRc::new(VecModel::from(
                    versions
                        .iter()
                        .map(|version| version.as_str().into())
                        .collect::<Vec<_>>(),
                )));
                self.versions.replace(versions);
            }
        }
        if let Some(version) = data["aeVersion"].as_str() {
            if version != self.version.borrow().as_str() {
                self.version.replace(version.into());
            }
            let index = self.versions.borrow().iter().position(|row| row == version);
            self.ui
                .set_version_index(index.map_or(-1, |index| index as i32));
        }
        self.refresh_groups();
    }

    fn refresh_groups(&self) {
        let filter = self.filter.borrow();
        let groups = self.groups.borrow();
        let filtered: Vec<_> = groups
            .iter()
            .filter(|row| {
                filter.is_empty()
                    || row.label.to_lowercase().contains(filter.as_str())
                    || row.vendor.to_lowercase().contains(filter.as_str())
            })
            .collect();
        if filtered.len() != self.shown_groups.row_count()
            || filtered.iter().enumerate().any(|(index, row)| {
                self.shown_groups
                    .row_data(index)
                    .is_none_or(|old| old.id != row.id)
            })
        {
            self.shown_groups
                .set_vec(filtered.into_iter().cloned().collect::<Vec<_>>());
            return;
        }
        for (index, row) in filtered.into_iter().enumerate() {
            if self.shown_groups.row_data(index).as_ref() != Some(row) {
                self.shown_groups.set_row_data(index, row.clone());
            }
        }
    }

    fn apply_host(&self, data: &Value) {
        let label = match data["hosts"].as_array() {
            Some(hosts) if !hosts.is_empty() => {
                let best = hosts
                    .iter()
                    .find(|host| host["foreground"] == true)
                    .or_else(|| hosts.iter().find(|host| host["editorVisible"] == true))
                    .unwrap_or(&hosts[0]);
                let version = best["version"].as_str().unwrap_or("已运行");
                if hosts.len() > 1 {
                    format!("运行 AE：{version}（{} 个实例）", hosts.len())
                } else {
                    format!("运行 AE：{version}")
                }
            }
            _ if data.get("error").is_some() => "运行 AE：读取失败".into(),
            _ => "运行 AE：未运行".into(),
        };
        self.ui.set_host_text(label.into());
    }

    fn apply_engine(&self, data: &Value) {
        let session = &data["session"];
        if !session.is_object() {
            return;
        }
        self.ui.set_engine_available(data["available"] == true);
        self.ui.set_engine_running(session["running"] == true);
        self.ui.set_engine_confirmed(session["confirmed"] == true);
        if session["confirmed"] == true && !self.restored.replace(true) {
            self.desktop.borrow_mut().reset_tray_tip();
            if self.ui.get_notice() == RESTORE_TIMEOUT {
                self.notice("", false);
            }
        }
        self.ui.set_engine_starting(session["starting"] == true);
        self.ui.set_engine_stopping(session["stopping"] == true);
        self.ui.set_engine_busy(session["busy"] == true);
        self.ui
            .set_effect_enabled(session["effectRequested"] == true);
        self.ui
            .set_language_enabled(session["languageRequested"] == true);
        let summary = match () {
            _ if session["confirmed"] == true => "当前配置引擎已就绪",
            _ if session["running"] == true
                && session["busy"] != true
                && string(data, "error").is_empty() =>
            {
                "已检测引擎，当前配置未确认"
            }
            _ => string(session, "summary"),
        };
        self.ui.set_engine_summary(summary.into());
        self.ui
            .set_effect_status(string(session, "effectStatus").into());
        self.ui
            .set_language_status(string(session, "languageStatus").into());
        self.ui
            .set_profile_directory(string(data, "profileDir").into());
        self.ui
            .global::<EngineState>()
            .set_dictionary_diagnostic(string(data, "dictDiag").into());
        self.ui.set_fixer_installed(data["fixerInstalled"] == true);
        let start_error = string(session, "startError");
        if !start_error.is_empty() {
            self.notice(start_error, true);
        }
        let stop_error = string(session, "stopError");
        if !stop_error.is_empty() {
            if !self.closing.get() || self.close_acknowledged.get() {
                self.closing.set(false);
            }
            self.notice(stop_error, true);
        } else if self.closing.get()
            && self.close_acknowledged.get()
            && !self.ui.get_engine_running()
            && !self.ui.get_engine_busy()
        {
            self.quit();
        }
        if let Some(message) = data["rescueResult"]["message"].as_str() {
            self.notice(message, data["rescueResult"]["ok"] == false);
        }
    }

    fn notice(&self, message: &str, error: bool) {
        self.ui.set_notice(message.into());
        self.ui.set_notice_error(error);
        self.sync_settings_workspace();
    }

    fn sync_hotkey(&self) {
        let shortcut = (self.ui.get_service_ready() && self.hotkey_eligible.get())
            .then(|| self.picker.shortcut());
        let available = self.desktop.borrow_mut().sync_hotkey(shortcut.as_deref());
        if shortcut.is_some() {
            self.picker.shortcut_available(available);
        }
    }

    fn request_foreground(&self) {
        if !self.ui.get_service_ready() {
            return;
        }
        if self.foreground_request.get() != ForegroundRequest::Idle {
            self.foreground_request.set(ForegroundRequest::Superseded);
        } else if self.send(FOREGROUND, "picker-foreground") {
            self.foreground_request.set(ForegroundRequest::Pending);
        }
    }

    fn native_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Open => {
                self.hide_settings_workspace();
                if self.show_window().is_ok() {
                    if self.ui.get_notice() == RESTORE_TIMEOUT {
                        self.ui.set_route(2);
                    }
                    self.desktop.borrow_mut().hide_tray();
                    platform::focus_window(self.ui.window());
                }
            }
            Event::Settings => {
                if let Err(error) = self.show_settings_workspace() {
                    self.notice(&error.to_string(), true);
                    self.native_event(Event::Open);
                    self.ui.set_route(4);
                }
            }
            Event::Exit => self.close(),
            Event::Picker => {
                if self.ui.get_service_ready() {
                    self.picker.open(&self.ui.global::<Theme>());
                }
            }
            Event::Foreground => {
                self.picker.foreground_changed();
                if self.hotkey_eligible.replace(false) {
                    self.sync_hotkey();
                }
                self.request_foreground();
            }
            Event::TaskbarCreated => self.desktop.borrow_mut().restore_tray(),
        }
    }

    fn show_settings_workspace(self: &Rc<Self>) -> Result<(), slint::PlatformError> {
        let mut settings = self.settings_workspace.borrow_mut();
        if settings.is_none() {
            let window = settings_window::create(&self.ui)?;
            let app = Rc::downgrade(self);
            window.on_open_workbench(move |section| {
                if let Some(app) = app.upgrade() {
                    app.ui.set_settings_section(section);
                    app.native_event(Event::Open);
                    app.ui.set_route(4);
                }
            });
            let main = self.ui.as_weak();
            let detached = window.as_weak();
            window.window().on_close_requested(move || {
                if let (Some(main), Some(detached)) = (main.upgrade(), detached.upgrade()) {
                    main.set_settings_section(detached.get_section());
                }
                CloseRequestResponse::HideWindow
            });
            settings.replace(window);
        }
        if let Some(window) = settings.as_ref() {
            if !window.window().is_visible() {
                let section = self.ui.get_settings_section();
                window.set_section(if matches!(section, 0 | 1 | 5) {
                    section
                } else {
                    0
                });
            }
            settings_window::sync(window, &self.ui);
            window.show()?;
            if window.window().is_minimized() {
                window.window().set_minimized(false);
            }
            platform::focus_window(window.window());
        }
        Ok(())
    }

    fn sync_settings_workspace(&self) {
        if let Some(window) = self.settings_workspace.borrow().as_ref()
            && window.window().is_visible()
        {
            settings_window::sync(window, &self.ui);
        }
    }

    fn hide_settings_workspace(&self) {
        if let Some(window) = self.settings_workspace.borrow().as_ref() {
            let _ = window.hide();
        }
    }

    fn show_window(self: &Rc<Self>) -> Result<(), String> {
        self.startup_visibility_pending.set(false);
        self.ui.show().map_err(|error| error.to_string())?;
        if self.ui.window().is_minimized() {
            self.ui.window().set_minimized(false);
        }
        self.background.set_visible(true);
        self.publish_main_window(3);
        Ok(())
    }

    fn resolve_startup_visibility(self: &Rc<Self>, restore_in_background: bool) {
        if !self.startup_visibility_pending.replace(false) || self.closing.get() {
            return;
        }
        if restore_in_background && self.desktop.borrow_mut().show_tray() {
            let app = Rc::downgrade(self);
            Timer::single_shot(Duration::from_secs(120), move || {
                if let Some(app) = app.upgrade()
                    && !app.restored.get()
                    && !app.closing.get()
                {
                    app.notice(RESTORE_TIMEOUT, true);
                    app.desktop.borrow_mut().set_tray_tip(RESTORE_TIMEOUT);
                }
            });
        } else if let Err(error) = self.show_window() {
            eprintln!("{error}");
            self.quit();
        }
    }

    fn publish_main_window(self: &Rc<Self>, attempts: u8) {
        if let Some(hwnd) = self.desktop.borrow_mut().attach_workbench(self.ui.window()) {
            self.lease.borrow_mut().publish_window(hwnd);
        } else if attempts > 0 {
            let app = Rc::downgrade(self);
            Timer::single_shot(Duration::from_millis(20), move || {
                if let Some(app) = app.upgrade() {
                    app.publish_main_window(attempts - 1);
                }
            });
        }
    }

    fn close(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        self.close_acknowledged.set(false);
        self.hide_settings_workspace();
        self.picker.close();
        if !self.ui.get_service_ready() || !self.send(CLOSE, "engine-stop-async") {
            self.quit();
        } else {
            self.sync_fast_timer();
        }
    }

    fn quit(&self) {
        let _ = slint::quit_event_loop();
    }
}

fn plugin_row(data: &Value) -> PluginRow {
    PluginRow {
        id: string(data, "id").into(),
        label: string(data, "label").into(),
        vendor: string(data, "vendor").into(),
        files: integer(data, "fileCount"),
        effects: integer(data, "effects"),
        selected: data["selected"] == true,
        builtin: data["builtinAdobe"] == true,
    }
}

fn string<'a>(data: &'a Value, name: &str) -> &'a str {
    data[name].as_str().unwrap_or_default()
}

fn integer(data: &Value, name: &str) -> i32 {
    data[name]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or_default()
}
