//! Standalone desktop application services.

mod auto_translation;
mod capture;
mod corpus;
mod dictionary;
mod dictionary_lifecycle;
mod effect_picker;
mod effect_picker_preferences;
mod engine_start;
mod live_engine;
mod names;
mod panel_ui;
mod settings_ui;
mod translation;
mod translation_observed;
mod wallpaper_media;
mod wallpaper_ui;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use aelocalizer_core::inventory::{AeInstall, Inventory, ae_installs};
use aelocalizer_dictionary::{DictStore, Layer};
use aelocalizer_engine_api::{
    EngineBackend, EngineError, EngineStatus, HostIdentity, RustGuardBackend,
};
use aelocalizer_guard_runtime::{GuardRuntime, RuntimePhase, sys};
use aelocalizer_platform::{hosts, maintenance, settings, updater};
use aelocalizer_translation::CancellationToken;
use serde::Deserialize;
use serde_json::{Value, json};

use dictionary::Dictionary;
use panel_ui::{PanelCommand, PanelUi};
use settings_ui::SettingsUi;
use translation::Translation;
use wallpaper_ui::WallpaperUi;

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum Command {
    State,
    WorkbenchStartup {
        #[serde(default)]
        automatic: bool,
    },
    PickerForeground,
    PluginGroups,
    StartPluginScan {
        version: String,
    },
    PollPluginScan,
    SetPluginVersion {
        version: String,
    },
    PluginSelection {
        #[serde(flatten)]
        action: PluginSelection,
    },
    SetVersion {
        version: String,
    },
    Scan {
        version: String,
    },
    TogglePlugin {
        id: String,
    },
    SelectThirdParty,
    ClearSelection,
    SetChannels {
        effect: bool,
        language: bool,
    },
    Dictionary {
        #[serde(default)]
        query: String,
    },
    SaveWord {
        key: String,
        zh: String,
    },
    SaveScopedWord {
        key: String,
        zh: String,
    },
    ImportEffectNames {
        path: PathBuf,
    },
    Names {
        #[serde(default)]
        query: String,
        #[serde(default, rename = "onlyZh")]
        only_zh: bool,
        #[serde(default)]
        vendor: String,
    },
    SaveName {
        key: String,
        zh: String,
    },
    BatchClearNames {
        names: Vec<String>,
    },
    PreviewBatchNames {
        left: String,
        right: String,
    },
    WriteBatchNames {
        left: String,
        right: String,
    },
    PreviewPack {
        path: PathBuf,
    },
    ImportPack {
        path: PathBuf,
    },
    ExportPack {
        path: PathBuf,
    },
    Panel {
        #[serde(flatten)]
        action: PanelCommand,
    },
    ClearDictionary,
    StopAndClearDictionary,
    UndoClearDictionary,
    TranslationSettings,
    TestTranslationConnection,
    TranslationConnectionState,
    SaveTranslationSettings {
        #[serde(deserialize_with = "deserialize_ai_config")]
        config: aelocalizer_translation::AiConfig,
        key: Option<String>,
    },
    Translate {
        #[serde(default)]
        names: Vec<String>,
    },
    RetryTranslation,
    PollTranslation,
    CancelTranslation,
    DiscardDraft,
    RestoreTranslationKey,
    EditDraft {
        key: String,
        zh: String,
    },
    AcceptDraft,
    SettingsUi,
    SetUiTheme {
        theme: String,
    },
    SetAccent {
        accent: String,
    },
    SetDensity {
        density: String,
    },
    SetFontScale {
        scale: String,
    },
    SetUiFont {
        name: String,
    },
    SetTextColor {
        color: String,
    },
    SetReduceMotion {
        enabled: bool,
    },
    SetPlate {
        #[serde(deserialize_with = "deserialize_plate")]
        plate: f64,
    },
    ResetAppearance,
    WallpaperState,
    WallpaperLocal {
        path: PathBuf,
    },
    WallpaperClear,
    WallpaperAdjust {
        name: String,
        value: Value,
    },
    WallpaperPreset {
        name: String,
    },
    SetAutoScan {
        enabled: bool,
    },
    SetStartup {
        enabled: bool,
    },
    DataUsage,
    OpenDataDir,
    ResourcePath {
        resource: Resource,
    },
    ClearAiCache,
    Diagnostic,
    OpenEngineLog,
    SetUpdateRepository {
        repository: String,
    },
    UpdateCheck,
    UpdateDownload,
    UpdateInstall,
    OpenUpdateFolder,
    HostState,
    WorkbenchPoll {
        #[serde(default)]
        history: bool,
    },
    EngineState,
    EngineTick,
    RememberBackground,
    SetChannelAuto {
        kind: String,
        on: bool,
    },
    EngineStart,
    EngineStartAsync,
    EngineRestoreBackground,
    EngineRestoreBackgroundAsync,
    EngineStop,
    EngineStopAsync,
    EngineLaunch,
    EngineFixerInstall,
    EngineFixerRemove,
    EngineRetrust,
    EngineEnableSelection,
    EngineEnableThirdParty,
    EnginePluginEnabled {
        vendor: String,
        enabled: bool,
    },
    EngineRescueTarget,
    EngineStopAll {
        #[serde(rename = "targetToken")]
        target_token: String,
    },
    EngineDismissDialogs,
    Preflight,
    CompatIssues,
    SetCompatVendorEnabled {
        vendor: String,
        path: PathBuf,
        enabled: bool,
    },
    CaptureMissing,
    CaptureCatalog,
    CaptureCatalogPoll,
    CorpusFullDiff,
    CommitCapturedWords {
        #[serde(default)]
        pairs: Vec<CapturedPair>,
    },
    EffectOptions {
        #[serde(default, rename = "includeVerified")]
        include_verified: bool,
    },
    SaveEffectOption {
        effect: String,
        parameter: String,
        en: String,
        zh: String,
    },
    CaptureHistory,
    CapturePoll {
        #[serde(default)]
        history: bool,
    },
    SetAutoTranslation {
        enabled: bool,
        history: Option<bool>,
    },
    TranslateComposition {
        history: Option<bool>,
    },
    CaptureRetry {
        history: Option<bool>,
    },
    PickerOpen,
    PickerDismiss,
    PickerAdd {
        id: String,
    },
    PickerRemove {
        index: usize,
    },
    PickerView {
        query: String,
        selected: bool,
        favorites_only: bool,
        layer: bool,
        favorites: Vec<String>,
        recent: Vec<String>,
    },
    PickerViewPreferred {
        query: String,
        layer: bool,
    },
    PickerSettings,
    PickerSaveSettings {
        settings: effect_picker_preferences::PreferencesPatch,
    },
    PickerToggleFavorite {
        id: String,
    },
    LockAutoTranslation {
        #[serde(rename = "batchId")]
        batch_id: String,
        kind: String,
        effect: String,
        parameter: String,
        en: String,
        zh: String,
    },
    UndoAutoTranslation {
        #[serde(rename = "batchId")]
        batch_id: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum PluginSelection {
    Toggle { id: String },
    SelectThirdParty,
    Clear,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Resource {
    DataDirectory,
    EngineLog,
    UpdateDirectory,
}

#[derive(Deserialize)]
pub struct CapturedPair {
    #[serde(default)]
    en: String,
    #[serde(default)]
    zh: String,
}

/// Reads the config through `Value` so `arbitrary_precision` floats survive
/// the buffering that serde applies to internally tagged enums.
fn deserialize_ai_config<'de, D>(
    deserializer: D,
) -> Result<aelocalizer_translation::AiConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

fn deserialize_plate<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer)?
        .as_f64()
        .ok_or_else(|| serde::de::Error::custom("界面底板透明度应为数值"))
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Input(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Dictionary(#[from] aelocalizer_dictionary::Error),
    #[error(transparent)]
    Translation(#[from] aelocalizer_translation::AiError),
    #[error(transparent)]
    Panel(#[from] aelocalizer_panels::Error),
    #[error("{0}")]
    Settings(String),
    #[error("{0}")]
    Engine(String),
}

pub struct Workbench {
    root: PathBuf,
    installs: Vec<AeInstall>,
    include_common: bool,
    version: Option<String>,
    inventory: Option<Inventory>,
    pending_channels: ChannelSwitches,
    start_channels_after_scan: bool,
    plugin_scan: Option<(String, Receiver<Inventory>)>,
    restore_after_scan: bool,
    dictionary: Dictionary,
    translation: Translation,
    auto_translation: auto_translation::AutoTranslation,
    picker: effect_picker::Picker,
    picker_preferences: effect_picker_preferences::Preferences,
    catalog_job: Option<CatalogJob>,
    settings_ui: SettingsUi,
    panel: PanelUi,
    wallpaper_ui: WallpaperUi,
    engine_generation: u64,
    engine_requested: bool,
    failed_reconnects: BTreeMap<(u32, u64), Instant>,
    engine_job: Option<EngineJob>,
    last_start: Option<engine_start::StartReceipt>,
    start_error: Option<String>,
    stop_error: Option<String>,
    rescue_result: Option<Value>,
    rescue_target: Option<(String, hosts::AeHost)>,
}

struct CatalogJob {
    cancel: aelocalizer_translation::CancellationToken,
    reply: Receiver<std::io::Result<capture::CatalogReport>>,
    snapshot: Value,
}

#[derive(Clone, Copy, Default)]
struct ChannelSwitches {
    effect: Option<bool>,
    language: Option<bool>,
}

impl ChannelSwitches {
    fn apply(self, inventory: &mut Inventory) {
        for group in &mut inventory.groups {
            if let Some(on) = self.effect {
                group.channels.effect = on;
            }
            if let Some(on) = self.language {
                group.channels.language = on;
            }
        }
    }
}

enum EngineJob {
    Start(StartJob),
    Stop {
        result: Receiver<Result<(), Error>>,
        rescue_pid: Option<u32>,
    },
}

struct StartJob {
    result: Receiver<Result<Option<engine_start::PreparedStart>, Error>>,
    cancel: CancellationToken,
    next: AfterStart,
    show_error: bool,
    launched: Option<engine_start::LaunchedGuard>,
    reconnect_target: Option<HostIdentity>,
}

struct EngineObservation {
    available: bool,
    owned: bool,
    runtime_phase: RuntimePhase,
    status: Result<Option<EngineStatus>, EngineError>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterStart {
    None,
    Refresh,
    Stop,
    Abort,
}

impl Drop for Workbench {
    fn drop(&mut self) {
        self.drain_engine_job();
    }
}

impl Drop for CatalogJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn update_client(pid: u32) -> Result<sys::HostIdentity, Error> {
    let executable = std::env::current_exe()?;
    let image = sys::normalize_image(&executable.to_string_lossy());
    let directory = Path::new(&image).parent();
    sys::process_identity(pid)
        .ok()
        .flatten()
        .filter(|client| {
            pid != std::process::id()
                && directory.is_some()
                && Path::new(&client.image).parent() == directory
        })
        .ok_or(Error::Input("客户端进程与本服务的安装目录不匹配"))
}

impl Workbench {
    pub fn local(root: PathBuf) -> Self {
        Self::with_installs(root, ae_installs(), true)
    }

    pub fn for_service(client_pid: Option<u32>) -> Result<Self, Error> {
        let client = client_pid.map(update_client).transpose()?;
        let root = settings::prepare_data_root()
            .map_err(|error| Error::Settings(format!("无法初始化 Rust 配置：{error}")))?;
        let mut app = Self::local(root);
        app.settings_ui.set_update_client(client);
        Ok(app)
    }

    pub fn shutdown_service(&mut self) -> Result<(), Error> {
        self.translation.cancel();
        self.auto_translation.reset();
        self.catalog_job = None;
        if self.engine_requested || self.engine_job.is_some() || self.stop_error.is_some() {
            self.engine_stop()?;
        }
        Ok(())
    }

    pub fn with_installs(root: PathBuf, installs: Vec<AeInstall>, include_common: bool) -> Self {
        Self {
            dictionary: Dictionary::new(&root),
            translation: Translation::new(&root),
            auto_translation: auto_translation::AutoTranslation::new(&root),
            picker: effect_picker::Picker::default(),
            picker_preferences: effect_picker_preferences::Preferences::default(),
            catalog_job: None,
            settings_ui: SettingsUi::new(&root),
            panel: PanelUi::new(&root),
            wallpaper_ui: WallpaperUi::new(&root),
            engine_generation: 0,
            engine_requested: false,
            failed_reconnects: BTreeMap::new(),
            engine_job: None,
            last_start: None,
            start_error: None,
            stop_error: None,
            rescue_result: None,
            rescue_target: None,
            root,
            installs,
            include_common,
            version: None,
            inventory: None,
            pending_channels: ChannelSwitches::default(),
            start_channels_after_scan: false,
            plugin_scan: None,
            restore_after_scan: false,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn handle(&mut self, command: Command) -> Result<Value, Error> {
        let refresh_dictionary = matches!(
            &command,
            Command::SaveWord { .. }
                | Command::SaveScopedWord { .. }
                | Command::ImportEffectNames { .. }
                | Command::SaveName { .. }
                | Command::BatchClearNames { .. }
                | Command::WriteBatchNames { .. }
                | Command::ImportPack { .. }
                | Command::ClearDictionary
                | Command::UndoClearDictionary
                | Command::AcceptDraft
                | Command::CommitCapturedWords { .. }
                | Command::SaveEffectOption { .. }
                | Command::LockAutoTranslation { .. }
                | Command::UndoAutoTranslation { .. }
        );
        let result = self.apply(command)?;
        if refresh_dictionary {
            self.reload_active_engine()?;
        }
        Ok(result)
    }

    fn apply(&mut self, command: Command) -> Result<Value, Error> {
        match command {
            Command::State => Ok(self.state()),
            Command::WorkbenchStartup { automatic } => Ok(self.workbench_startup(automatic)),
            Command::PickerForeground => Ok(json!({
                "eligible": hosts::foreground().is_some_and(|host| host.editor_visible),
            })),
            Command::PluginGroups => Ok(self.inventory_view(None)),
            Command::StartPluginScan { version } => self.start_plugin_scan(&version),
            Command::PollPluginScan => self.poll_plugin_scan(),
            Command::SetPluginVersion { version } => {
                self.set_version(&version)?;
                Ok(self.inventory_view(None))
            }
            Command::PluginSelection { action } => {
                let id = match &action {
                    PluginSelection::Toggle { id } => Some(id.clone()),
                    _ => None,
                };
                self.apply_plugin_selection(action)?;
                Ok(self.inventory_view(id.as_deref()))
            }
            Command::SetVersion { version } => {
                self.set_version(&version)?;
                Ok(self.state())
            }
            Command::Scan { version } => {
                self.scan(&version)?;
                Ok(self.state())
            }
            Command::TogglePlugin { id } => {
                self.apply_plugin_selection(PluginSelection::Toggle { id })?;
                Ok(self.state())
            }
            Command::SelectThirdParty => {
                self.apply_plugin_selection(PluginSelection::SelectThirdParty)?;
                Ok(self.state())
            }
            Command::ClearSelection => {
                self.apply_plugin_selection(PluginSelection::Clear)?;
                Ok(self.state())
            }
            Command::SetChannels { effect, language } => {
                self.update_selection(|inventory| {
                    inventory.set_all_channels(effect, language);
                    Ok(())
                })?;
                Ok(self.state())
            }
            Command::Dictionary { query } => self.dictionary.view(&query),
            Command::SaveWord { key, zh } => self.dictionary.save_word(&key, &zh),
            Command::SaveScopedWord { key, zh } => self.dictionary.save_scoped(&key, &zh),
            Command::ImportEffectNames { path } => self.dictionary.import_effect_names(&path),
            Command::Names {
                query,
                only_zh,
                vendor,
            } => self.names(&query, only_zh, &vendor),
            Command::SaveName { key, zh } => self.save_name(&key, &zh),
            Command::BatchClearNames { names } => self.batch_clear_names(&names),
            Command::PreviewBatchNames { left, right } => {
                Ok(names::batch_write(&left, &right, &self.known_names()).preview)
            }
            Command::WriteBatchNames { left, right } => self.write_batch_names(&left, &right),
            Command::PreviewPack { path } => self.dictionary.preview_pack(&path),
            Command::ImportPack { path } => self.dictionary.import_pack(&path),
            Command::ExportPack { path } => self.dictionary.export_pack(&path),
            Command::Panel { action } => {
                if self.settings_ui.installing_update() && !matches!(action, PanelCommand::State) {
                    return Err(Error::Input("正在准备更新安装"));
                }
                let installs = &self.installs;
                let translation = &self.translation;
                self.panel.handle(
                    action,
                    || {
                        installs
                            .iter()
                            .map(|install| install.root.join("Support Files/AfterFX.exe"))
                            .collect()
                    },
                    || translation.resolved_config(),
                )
            }
            Command::ClearDictionary => self.dictionary.clear(),
            Command::StopAndClearDictionary => self.stop_and_clear_dictionary(),
            Command::UndoClearDictionary => self.restore_cleared_dictionary(),
            Command::TranslationSettings => Ok(self.translation.settings()),
            Command::TestTranslationConnection => self.translation.test_connection(),
            Command::TranslationConnectionState => Ok(self.translation.connection_state()),
            Command::SaveTranslationSettings { config, key } => {
                let result = self.translation.save_settings(config, key)?;
                self.auto_translation.reconfigured();
                Ok(result)
            }
            Command::Translate { names } => self.start_translation(names, false),
            Command::RetryTranslation => {
                let names = self.translation.retry_names(&mut self.dictionary)?;
                if names.is_empty() {
                    Ok(self.translation.poll())
                } else {
                    self.start_translation(names, true)
                }
            }
            Command::PollTranslation => Ok(self.translation.poll()),
            Command::CancelTranslation => Ok(self.translation.cancel()),
            Command::DiscardDraft => self.translation.discard(),
            Command::RestoreTranslationKey => self.translation.restore_key(),
            Command::EditDraft { key, zh } => {
                self.translation.edit(&key, &zh, &mut self.dictionary)
            }
            Command::AcceptDraft => self.translation.accept(&mut self.dictionary),
            Command::SettingsUi => Ok(self.settings_ui.snapshot()),
            Command::SetUiTheme { theme } => Ok(self.settings_ui.set_theme(&theme)),
            Command::SetAccent { accent } => Ok(self.settings_ui.set_accent(&accent)),
            Command::SetDensity { density } => Ok(self.settings_ui.set_density(&density)),
            Command::SetFontScale { scale } => Ok(self.settings_ui.set_font_scale(&scale)),
            Command::SetUiFont { name } => Ok(self.settings_ui.set_ui_font(&name)),
            Command::SetTextColor { color } => Ok(self.settings_ui.set_text_color(&color)),
            Command::SetReduceMotion { enabled } => Ok(self.settings_ui.set_reduce_motion(enabled)),
            Command::SetPlate { plate } => self.settings_ui.set_plate(plate),
            Command::ResetAppearance => Ok(self.settings_ui.reset_appearance()),
            Command::WallpaperState => Ok(self.wallpaper_ui.state()),
            Command::WallpaperLocal { path } => self.wallpaper_ui.set_local(&path),
            Command::WallpaperClear => self.wallpaper_ui.clear(),
            Command::WallpaperAdjust { name, value } => self.wallpaper_ui.adjust(&name, &value),
            Command::WallpaperPreset { name } => {
                let state = self.wallpaper_ui.preset(&name)?;
                self.settings_ui.reload_plate();
                Ok(state)
            }
            Command::SetAutoScan { enabled } => Ok(self.settings_ui.set_auto_scan(enabled)),
            Command::SetStartup { enabled } => self
                .settings_ui
                .set_startup_with_ae(enabled)
                .map_err(Error::Settings),
            Command::DataUsage => Ok(json!({ "text": self.settings_ui.data_usage() })),
            Command::OpenDataDir => {
                self.settings_ui.open_data_dir();
                Ok(json!({}))
            }
            Command::ResourcePath { resource } => {
                let path = match resource {
                    Resource::DataDirectory => self.root.clone(),
                    Resource::EngineLog => self.engine_log_path()?,
                    Resource::UpdateDirectory => self.settings_ui.update_folder(),
                };
                Ok(json!({ "path": path }))
            }
            Command::ClearAiCache => Ok(self.settings_ui.clear_ai_cache()),
            Command::Diagnostic => Ok(self.diagnostic()),
            Command::OpenEngineLog => {
                std::process::Command::new("notepad.exe")
                    .arg(self.engine_log_path()?)
                    .spawn()?;
                Ok(json!({}))
            }
            Command::SetUpdateRepository { repository } => {
                Ok(self.settings_ui.set_update_repository(&repository))
            }
            Command::UpdateCheck => Ok(self.settings_ui.check_update()),
            Command::UpdateDownload => Ok(self.settings_ui.download_update()),
            Command::UpdateInstall => {
                if self.engine_job.is_some() || self.translation.running() || self.panel.busy() {
                    return Err(Error::Input("请等待当前操作完成"));
                }
                Ok(self.settings_ui.install_update())
            }
            Command::OpenUpdateFolder => {
                self.settings_ui.open_update_folder();
                Ok(json!({}))
            }
            Command::HostState => Ok(host_state()),
            Command::WorkbenchPoll { history } => {
                let hosts = hosts::discover();
                let engine = self.poll_engine(true, hosts.as_deref().ok());
                let capture = self.capture_poll(history).ok();
                Ok(json!({ "host": host_state_view(hosts), "engine": engine, "capture": capture }))
            }
            Command::EngineState => Ok(self.engine_view()),
            Command::EngineTick => Ok(self.poll_engine(false, None)),
            Command::RememberBackground => {
                if self.engine_view()["session"]["confirmed"] != true {
                    return Err(Error::Input("请等待汉化引擎就绪后再转入后台"));
                }
                if !settings::put(&self.root, "background_on_ae_startup", json!(true)) {
                    return Err(Error::Input("无法保存后台恢复设置"));
                }
                Ok(json!({}))
            }
            Command::SetChannelAuto { kind, on } => self.set_channel_auto(&kind, on),
            Command::EngineStart => {
                self.engine_start(None)?;
                Ok(self.engine_view())
            }
            Command::EngineStartAsync => {
                self.start_engine_async(true)?;
                Ok(self.engine_status_view())
            }
            Command::EngineRestoreBackground | Command::EngineRestoreBackgroundAsync => {
                Ok(self.restore_engine(matches!(command, Command::EngineRestoreBackgroundAsync)))
            }
            Command::EngineStop => self.engine_stop(),
            Command::EngineStopAsync => self.engine_stop_async(),
            Command::EngineLaunch => self.launch_ae(),
            Command::EngineFixerInstall => self.change_fixer(true),
            Command::EngineFixerRemove => self.change_fixer(false),
            Command::EngineRetrust => {
                let install = self.current_install()?;
                let image = maintenance::installed_exe(&install.root)
                    .ok_or(Error::Input("未找到 AfterFX.exe"))?;
                let count = maintenance::trust_modules(&self.root, &install.version, &image)?;
                Ok(json!({ "message": format!("已重新信任当前 AE（{count} 个模块）") }))
            }
            Command::EngineEnableSelection => self.enable_runtime_selection(true),
            Command::EngineEnableThirdParty => self.enable_runtime_selection(false),
            Command::EnginePluginEnabled { vendor, enabled } => {
                self.update_selection(|inventory| {
                    for group in inventory
                        .groups
                        .iter_mut()
                        .filter(|group| group.vendor == vendor)
                    {
                        group.selected = enabled;
                    }
                    Ok(())
                })?;
                Ok(json!({ "message": "插件选择已保存" }))
            }
            Command::EngineRescueTarget => self.prepare_rescue(),
            Command::EngineStopAll { target_token } => self.stop_and_end_ae(&target_token),
            Command::EngineDismissDialogs => self.dismiss_ae_dialogs(),
            Command::Preflight => Ok(json!({ "items": self.preflight() })),
            #[cfg(windows)]
            Command::CompatIssues => {
                Ok(json!({ "items": aelocalizer_platform::compatibility::issues()? }))
            }
            #[cfg(not(windows))]
            Command::CompatIssues => Ok(json!({ "items": [] })),
            Command::SetCompatVendorEnabled {
                vendor,
                path,
                enabled,
            } => {
                #[cfg(windows)]
                {
                    use aelocalizer_platform::compatibility;
                    if vendor != compatibility::VENDOR {
                        return Err(Error::Input("不支持此厂商的插件目录操作"));
                    }
                    let message = compatibility::set_enabled(&path, enabled, true)?;
                    Ok(json!({ "message": message, "items": compatibility::issues()? }))
                }
                #[cfg(not(windows))]
                {
                    let _ = (vendor, path, enabled);
                    Err(Error::Input("插件目录操作仅在 Windows 可用"))
                }
            }
            Command::CaptureMissing => {
                let snapshot = self.capture_snapshot();
                if snapshot.is_object() {
                    Ok(capture::from_live(
                        &snapshot,
                        self.dictionary.store()?,
                        &known_names(self.inventory.as_ref()),
                    ))
                } else {
                    Ok(capture::missing(Self::capture_available()))
                }
            }
            Command::CaptureCatalog => self.start_catalog_capture(),
            Command::CaptureCatalogPoll => self.poll_catalog_capture(),
            Command::CorpusFullDiff => {
                let root = self.root.clone();
                let version = self.current_version();
                let effect_names = known_names(self.inventory.as_ref());
                corpus::diff(
                    &root,
                    version.as_deref(),
                    self.dictionary.store()?.resolve(),
                    &effect_names,
                )
            }
            Command::CommitCapturedWords { pairs } => {
                let path = self.dictionary.path.clone();
                let pairs: Vec<capture::Pair> = pairs
                    .into_iter()
                    .map(|pair| capture::Pair {
                        en: pair.en,
                        zh: pair.zh,
                    })
                    .collect();
                let store = self.dictionary.store()?;
                capture::commit(store, &path, &pairs)
            }
            Command::EffectOptions { include_verified } => {
                let root = self.root.clone();
                let snapshot = self.capture_snapshot();
                let store = self.dictionary.store()?;
                Ok(capture::effect_options(
                    store,
                    &root,
                    include_verified,
                    &snapshot,
                    Self::capture_available(),
                ))
            }
            Command::SaveEffectOption {
                effect,
                parameter,
                en,
                zh,
            } => {
                let path = self.dictionary.path.clone();
                let root = self.root.clone();
                let snapshot = self.capture_snapshot();
                let store = self.dictionary.store()?;
                capture::save_effect_option(
                    store, &path, &root, &effect, &parameter, &en, &zh, &snapshot,
                )
            }
            Command::CaptureHistory => self.capture_poll(true),
            Command::CapturePoll { history } => self.capture_poll(history),
            Command::SetAutoTranslation { enabled, history } => {
                self.auto_translation.enable(&self.root, enabled)?;
                self.capture_poll(history.unwrap_or(true))
            }
            Command::TranslateComposition { history } => {
                self.update_auto_session(Self::capture_available());
                let config = self.translation.resolved_config();
                let diag = self
                    .engine_runtime()
                    .paths()
                    .out
                    .join("label_diagnostics.json");
                self.auto_translation.translate_now(
                    &self.root,
                    &mut self.dictionary,
                    config,
                    &diag,
                )?;
                self.capture_poll(history.unwrap_or(true))
            }
            Command::CaptureRetry { history } => {
                self.update_auto_session(Self::capture_available());
                self.auto_translation.retry_pending(
                    &self.root,
                    &mut self.dictionary,
                    self.translation.resolved_config(),
                )?;
                self.capture_poll(history.unwrap_or(true))
            }
            Command::PickerOpen => {
                self.picker.open(&self.root)?;
                Ok(json!({}))
            }
            Command::PickerDismiss => {
                self.picker.dismiss();
                Ok(json!({}))
            }
            Command::PickerAdd { id } => {
                let epoch = self.picker_guard_epoch().and_then(|guard| {
                    self.auto_translation
                        .addition_epoch(self.picker.edit_host()?, &id, guard)
                });
                self.picker.add(&self.root, &id, epoch)?;
                Ok(json!({}))
            }
            Command::PickerRemove { index } => {
                self.picker.remove(&self.root, index)?;
                Ok(json!({}))
            }
            Command::PickerView {
                query,
                selected,
                favorites_only,
                layer,
                favorites,
                recent,
            } => {
                self.poll_picker()?;
                Ok(self
                    .picker
                    .view(&query, selected, favorites_only, layer, &favorites, &recent))
            }
            Command::PickerViewPreferred { query, layer } => {
                self.preferred_picker_view(&query, layer)
            }
            Command::PickerSettings => Ok(self.picker_preferences.refresh(&self.root).clone()),
            Command::PickerSaveSettings { settings } => {
                self.picker_preferences.save(&self.root, settings)
            }
            Command::PickerToggleFavorite { id } => {
                self.picker_preferences.toggle_favorite(&self.root, &id)
            }
            Command::LockAutoTranslation {
                batch_id,
                kind,
                effect,
                parameter,
                en,
                zh,
            } => {
                let path = self.dictionary.path.clone();
                let store = self.dictionary.store()?;
                capture::lock_history_row(
                    store,
                    &path,
                    capture::HistoryLock {
                        batch_id: &batch_id,
                        kind: &kind,
                        effect: &effect,
                        parameter: &parameter,
                        en: &en,
                        zh: &zh,
                    },
                )
            }
            Command::UndoAutoTranslation { batch_id } => {
                let path = self.dictionary.path.clone();
                let store = self.dictionary.store()?;
                capture::undo_history_batch(store, &path, &batch_id)
            }
        }
    }

    fn start_translation(&mut self, names: Vec<String>, retry: bool) -> Result<Value, Error> {
        if self.settings_ui.installing_update() {
            return Err(Error::Input("正在准备更新安装"));
        }
        let observation = if names.is_empty() && self.inventory.is_some() {
            self.capture_snapshot_for(true)
        } else {
            Value::Null
        };
        self.start_translation_from_snapshot(names, retry, &observation)
    }

    fn start_translation_from_snapshot(
        &mut self,
        names: Vec<String>,
        retry: bool,
        observation: &Value,
    ) -> Result<Value, Error> {
        let explicit = !names.is_empty();
        let rows = if explicit {
            self.inventory
                .as_ref()
                .map(|inventory| {
                    names::collect_rows(inventory, &BTreeMap::new(), &BTreeMap::new(), None, false)
                })
                .unwrap_or_default()
        } else {
            let inventory = self
                .inventory
                .as_ref()
                .ok_or(Error::Input("请先扫描插件"))?;
            translation::selected_effects(inventory, self.dictionary.reload()?)?
        };
        let mut names = if explicit {
            names
        } else {
            rows.iter().map(|row| row.en.clone()).collect()
        };
        let requested: BTreeSet<_> = names.iter().map(String::as_str).collect();
        let mut contexts: BTreeMap<_, _> = rows
            .into_iter()
            .filter(|row| requested.contains(row.en.as_str()))
            .map(|row| {
                (
                    row.en,
                    aelocalizer_translation::TermContext {
                        kind: "effect".into(),
                        plugin: row.suite,
                        gbk_bytes: (row.slot > 0).then_some(row.slot),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut menus = Vec::new();
        if !explicit
            && observation.is_object()
            && let Some(inventory) = &self.inventory
        {
            let observed = translation_observed::contexts(
                inventory,
                self.dictionary.store()?,
                &self.root,
                observation,
            );
            names.extend(observed.contexts.keys().cloned());
            contexts.extend(observed.contexts);
            menus = observed.menus;
        }
        self.translation.start(
            names,
            contexts,
            menus,
            explicit,
            retry,
            &mut self.dictionary,
        )
    }

    fn poll_picker(&mut self) -> Result<(), Error> {
        let added = self
            .picker
            .poll(self.inventory.as_ref(), self.dictionary.store()?.resolve());
        if let Some(added) = added
            && let Some(guard) = self.picker_guard_epoch()
        {
            let diag = self
                .engine_runtime()
                .paths()
                .out
                .join("label_diagnostics.json");
            if let Err(error) = self.auto_translation.accept_addition(
                added,
                guard,
                &self.root,
                &mut self.dictionary,
                || self.translation.resolved_config(),
                &diag,
            ) {
                eprintln!("无法补译快速添加的效果：{error}");
            }
        }
        Ok(())
    }

    fn preferred_picker_view(&mut self, query: &str, layer: bool) -> Result<Value, Error> {
        self.poll_picker()?;
        let settings = self.picker_preferences.snapshot(&self.root);
        let view = self.picker.view(
            query,
            settings["selectedOnly"] == true,
            settings["favoritesOnly"] == true,
            layer,
            &effect_picker_preferences::strings(settings.get("favorites")),
            &effect_picker_preferences::strings(settings.get("recent")),
        );
        if let Some(id) = view["applied"].as_str()
            && let Err(error) = self.picker_preferences.record_recent(&self.root, id)
        {
            // The effect is already added in AE, so its success receipt stays intact.
            eprintln!("无法保存快速找效果的最近使用记录：{error}");
        }
        Ok(view)
    }

    fn engine_log_path(&self) -> Result<PathBuf, Error> {
        let path = self.engine_runtime().paths().log.clone();
        if !path.is_file() {
            return Err(Error::Input("尚未生成引擎日志"));
        }
        Ok(path)
    }

    fn current_version(&self) -> Option<String> {
        self.version
            .clone()
            .or_else(|| {
                settings::get(&self.root, "ae_version").and_then(|value| {
                    value
                        .as_str()
                        .filter(|version| {
                            self.installs
                                .iter()
                                .any(|install| install.version == *version)
                        })
                        .map(str::to_owned)
                })
            })
            .or_else(|| {
                self.inventory
                    .as_ref()
                    .map(|inventory| inventory.ae_version.clone())
            })
            .or_else(|| self.installs.first().map(|install| install.version.clone()))
    }

    fn state(&mut self) -> Value {
        let mut view = self.inventory_view(None);
        view["nameStats"] = json!(self.name_stats());
        view
    }

    fn workbench_startup(&mut self, automatic: bool) -> Value {
        let restore = automatic && self.background_restore_enabled();
        let scan = if (restore || self.settings_ui.auto_scan_enabled())
            && let Some(version) = self.current_version()
        {
            self.start_plugin_scan(&version)
        } else {
            Ok(Value::Null)
        };
        self.restore_after_scan = restore && scan.is_ok() && self.plugin_scan.is_some();
        let mut status = self.inventory_view(None);
        status["restoreInBackground"] = json!(restore);
        status["scanPending"] = json!(self.plugin_scan.is_some());
        if let Err(error) = scan {
            status["scanError"] = json!(error.to_string());
        }
        status
    }

    fn inventory_view(&self, id: Option<&str>) -> Value {
        let groups: Vec<_> = self.inventory.iter().flat_map(|inventory| &inventory.groups)
            .filter(|group| id.is_none_or(|id| group.id == id))
            .map(|g| json!({
            "id": g.id, "label": g.label, "vendor": g.vendor, "selected": g.selected,
            "fileCount": g.file_count(), "effects": g.effects_count(), "builtinAdobe": g.builtin_adobe(),
            "hasError": g.has_error(), "effect": g.channels.effect, "language": g.channels.language,
        })).collect();
        let selected: Vec<_> = self
            .inventory
            .iter()
            .flat_map(|inventory| &inventory.groups)
            .filter(|group| group.selected)
            .collect();
        json!({
            "version": updater::APP_VERSION,
            "installs": self.installs,
            "aeVersion": self.current_version(),
            "scanned": self.inventory.is_some(),
            "fileCount": self.inventory.as_ref().map_or(0, |inventory| inventory.scanned_files),
            "scanErrors": self.inventory.as_ref().map_or(0, |inventory| inventory.errors),
            "selectedCount": selected.len(),
            "selectedFiles": selected.iter().map(|group| group.files.len()).sum::<usize>(),
            "groups": groups,
        })
    }

    fn set_version(&mut self, version: &str) -> Result<(), Error> {
        self.check_engine_version(version)?;
        let version = self.install_for_version(version)?.version.clone();
        if !settings::put(&self.root, "ae_version", json!(version)) {
            return Err(Error::Input("保存 AE 版本失败"));
        }
        if self
            .inventory
            .as_ref()
            .is_some_and(|inventory| inventory.ae_version != version)
        {
            self.inventory = None;
        }
        if self
            .plugin_scan
            .as_ref()
            .is_some_and(|(scanning, _)| scanning != &version)
        {
            self.plugin_scan = None;
            self.restore_after_scan = false;
        }
        self.version = Some(version);
        self.translation.invalidate();
        Ok(())
    }

    fn install_for_version(&self, version: &str) -> Result<&AeInstall, Error> {
        self.installs
            .iter()
            .find(|install| install.version == version)
            .filter(|install| {
                !install.version.is_empty() && install.version.chars().all(|ch| ch.is_ascii_digit())
            })
            .ok_or(Error::Input("未找到该 After Effects 版本"))
    }

    fn scan(&mut self, version: &str) -> Result<(), Error> {
        self.check_engine_version(version)?;
        let inventory = Inventory::scan(self.install_for_version(version)?, self.include_common);
        self.plugin_scan = None;
        self.restore_after_scan = false;
        self.apply_plugin_scan(inventory).map(|_| ())
    }

    fn start_plugin_scan(&mut self, version: &str) -> Result<Value, Error> {
        self.check_engine_version(version)?;
        if self
            .plugin_scan
            .as_ref()
            .is_some_and(|(scanning, _)| scanning == version)
        {
            return Ok(json!({}));
        }
        let install = self.install_for_version(version)?.clone();
        let include_common = self.include_common;
        let (send, receive) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("aelocalizer-plugin-scan".into())
            .spawn(move || {
                let _ = send.send(Inventory::scan(&install, include_common));
            })?;
        self.plugin_scan = Some((version.to_owned(), receive));
        self.restore_after_scan = false;
        Ok(json!({}))
    }

    fn poll_plugin_scan(&mut self) -> Result<Value, Error> {
        let Some((_, receive)) = self.plugin_scan.as_ref() else {
            return Ok(json!({ "pending": false }));
        };
        let inventory = match receive.try_recv() {
            Ok(inventory) => inventory,
            Err(TryRecvError::Empty) => return Ok(json!({ "pending": true })),
            Err(TryRecvError::Disconnected) => {
                self.plugin_scan = None;
                self.restore_after_scan = false;
                return Err(Error::Input("插件扫描已中断"));
            }
        };
        self.plugin_scan = None;
        let restore = std::mem::take(&mut self.restore_after_scan);
        let starting = self.apply_plugin_scan(inventory)?;
        let mut status = self.inventory_view(None);
        if restore {
            status["engine"] = self.restore_engine(true);
        } else if starting {
            status["engine"] = self.engine_status_view();
        }
        Ok(status)
    }

    fn apply_plugin_scan(&mut self, mut inventory: Inventory) -> Result<bool, Error> {
        self.check_engine_version(&inventory.ae_version)?;
        // Read selection after scanning so edits made while the scan ran are retained.
        inventory.restore_selection(&self.selection_path(&inventory));
        let pending = self.pending_channels;
        if pending.effect.is_some() || pending.language.is_some() {
            pending.apply(&mut inventory);
            inventory.save_selection(&self.selection_path(&inventory))?;
        }
        self.pending_channels = ChannelSwitches::default();
        self.version = Some(inventory.ae_version.clone());
        self.inventory = Some(inventory);
        self.translation.invalidate();
        self.reload_active_engine()?;
        if std::mem::take(&mut self.start_channels_after_scan) {
            self.start_for_channel_switches(pending)
        } else {
            Ok(false)
        }
    }

    fn apply_plugin_selection(&mut self, action: PluginSelection) -> Result<(), Error> {
        self.update_selection(|inventory| {
            match action {
                PluginSelection::Toggle { id } => {
                    let group = inventory
                        .groups
                        .iter_mut()
                        .find(|group| group.id == id)
                        .ok_or(Error::Input("未找到该插件组"))?;
                    group.selected = !group.selected;
                }
                PluginSelection::SelectThirdParty => inventory.select_third_party(),
                PluginSelection::Clear => {
                    for group in &mut inventory.groups {
                        group.selected = false;
                    }
                }
            }
            Ok(())
        })
    }

    fn update_selection(
        &mut self,
        update: impl FnOnce(&mut Inventory) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut inventory = self.inventory.clone().ok_or(Error::Input("请先扫描插件"))?;
        update(&mut inventory)?;
        inventory.save_selection(&self.selection_path(&inventory))?;
        self.inventory = Some(inventory);
        self.translation.invalidate();
        self.reload_active_engine()
    }

    fn names(&mut self, query: &str, only_zh: bool, vendor: &str) -> Result<Value, Error> {
        let inventory = self
            .inventory
            .as_ref()
            .ok_or(Error::Input("请先扫描插件"))?;
        let rows = names::editor_rows(inventory, self.dictionary.store()?)?;
        let stats = names::stats(&rows);
        let filtered = names::filter(&rows, query, only_zh, vendor);
        let suites = names::suite_counts(&filtered);
        Ok(json!({
            "rows": filtered,
            "stats": stats,
            "filtered": filtered.len(),
            "vendors": names::vendors(&rows),
            "suites": suites,
            "nameStats": stats.summary(),
        }))
    }

    fn save_name(&mut self, key: &str, zh: &str) -> Result<Value, Error> {
        let key = key.trim();
        let zh = zh.trim();
        if key.is_empty() {
            return Err(Error::Input("缺少英文原名"));
        }
        let path = self.dictionary.path.clone();
        let mut store = DictStore::load(&path)?;
        let (original, prior_layer) = {
            let lookup = names::Lookup::new(store.resolve());
            (
                lookup.source_key(key).unwrap_or_else(|| key.to_owned()),
                lookup.get(key).map(|row| row.layer),
            )
        };
        let message = if zh.is_empty() {
            store.remove_user(&original);
            format!("已保存：{key} → （恢复词典原值）")
        } else {
            let target = match prior_layer {
                Some(Layer::User | Layer::UserLocked) => original.clone(),
                _ => key.to_owned(),
            };
            store.upsert_user(&target, zh, Some(true));
            format!("已保存：{key} → {zh}")
        };
        store.save(&path)?;
        self.dictionary.replace_store(store);
        let row = match &self.inventory {
            Some(inventory) => {
                let rows = names::editor_rows(inventory, self.dictionary.store()?)?;
                names::find(&rows, key).cloned()
            }
            None => None,
        };
        Ok(json!({ "message": message, "row": row }))
    }

    fn batch_clear_names(&mut self, names_list: &[String]) -> Result<Value, Error> {
        if names_list.is_empty() {
            return Err(Error::Input("请先勾选要处理的效果名"));
        }
        let path = self.dictionary.path.clone();
        let mut store = DictStore::load(&path)?;
        let originals: Vec<String> = {
            let lookup = names::Lookup::new(store.resolve());
            names_list
                .iter()
                .map(|name| {
                    lookup
                        .source_key(name)
                        .unwrap_or_else(|| name.trim().to_owned())
                })
                .collect()
        };
        let mut cleared = 0;
        for original in originals {
            if store.remove_user(&original) {
                cleared += 1;
            }
        }
        store.save(&path)?;
        self.dictionary.replace_store(store);
        let message = if cleared == 0 {
            "没有可清空的词条".to_owned()
        } else {
            format!("已清空 {cleared} 条效果名")
        };
        Ok(json!({ "cleared": cleared, "message": message }))
    }

    fn known_names(&self) -> BTreeSet<&str> {
        known_names(self.inventory.as_ref())
    }

    fn write_batch_names(&mut self, left: &str, right: &str) -> Result<Value, Error> {
        let batch = names::batch_write(left, right, &self.known_names());
        if batch.entries.is_empty() {
            return Err(Error::Input("请在右栏粘贴译名，每行一个"));
        }
        let path = self.dictionary.path.clone();
        let mut store = DictStore::load(&path)?;
        for (en, zh) in &batch.entries {
            if zh.is_empty() {
                let lookup = names::Lookup::new(store.resolve());
                let original = lookup.source_key(en).unwrap_or_else(|| en.to_string());
                store.remove_user(&original);
            } else {
                store.upsert_user(en, zh, Some(true));
            }
        }
        let mut message = format!("已写入 {} 条", batch.entries.len());
        if batch.skipped > 0 {
            message.push_str(&format!(" · {} 行无对应原名", batch.skipped));
        }
        if batch.unknown > 0 {
            message.push_str(&format!(" · 未识别 {} 行", batch.unknown));
        }
        store.save(&path)?;
        self.dictionary.replace_store(store);
        Ok(json!({ "message": message }))
    }

    fn engine_runtime(&self) -> GuardRuntime {
        GuardRuntime::new(self.root.clone(), Some(self.root.join("engine_dict")))
    }

    fn capture_snapshot(&self) -> Value {
        self.capture_snapshot_for(false)
    }

    fn capture_snapshot_for(&self, active_only: bool) -> Value {
        let runtime = self.engine_runtime();
        let backend = RustGuardBackend::new(&self.root);
        if self.owns_engine(&runtime)
            && let Ok(Some(status)) = backend.status()
            && (!active_only
                || (status.mode == "on" && !status.session_lost && !self.stopping_engine()))
            && let Some(identity) = &status.host
            && let Ok(hosts) = hosts::discover()
            && let Some(host) = hosts
                .iter()
                .find(|host| host.pid == identity.pid && host.creation_time == identity.ctime)
        {
            return auto_translation::menu_report(
                &runtime.paths().out.join("label_diagnostics.json"),
                host,
            );
        }
        Value::Null
    }

    fn start_catalog_capture(&mut self) -> Result<Value, Error> {
        if self.catalog_job.is_some() {
            return Ok(json!({"running":true}));
        }
        let runtime = self.engine_runtime();
        let status = if self.owns_engine(&runtime) {
            RustGuardBackend::new(&self.root).status().ok().flatten()
        } else {
            None
        };
        let owned = status.as_ref().and_then(|status| status.host.as_ref());
        let running = hosts::discover()?;
        let host = match capture::catalog_target(&running, owned) {
            Ok(host) => host.clone(),
            Err(message) => {
                return Ok(json!({"available":false,"seen":0,"items":[],"message":message}));
            }
        };
        let snapshot = if owned.is_some() {
            auto_translation::menu_report(
                &runtime.paths().out.join("label_diagnostics.json"),
                &host,
            )
        } else {
            Value::Null
        };
        let root = self.root.clone();
        let cancel = aelocalizer_translation::CancellationToken::default();
        let work_cancel = cancel.clone();
        let (send, reply) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("aelocalizer-capture-catalog".into())
            .spawn(move || {
                let _ = send.send(capture::read_catalog(&root, &host, &work_cancel));
            })?;
        self.catalog_job = Some(CatalogJob {
            cancel,
            reply,
            snapshot,
        });
        Ok(json!({"running":true}))
    }

    fn poll_catalog_capture(&mut self) -> Result<Value, Error> {
        let Some(job) = &self.catalog_job else {
            return Ok(json!({"running":false}));
        };
        let reply = match job.reply.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => return Ok(json!({"running":true})),
            Err(TryRecvError::Disconnected) => Err(std::io::Error::other("全量枚举已中断")),
        };
        let done = self.catalog_job.take().expect("catalog reply has a job");
        Ok(capture::catalog_result(
            reply?,
            &done.snapshot,
            self.dictionary.store()?,
        ))
    }

    fn capture_available() -> bool {
        live_engine::GuardPackage::directory()
            .is_some_and(|dir| dir.join(aelocalizer_guard_runtime::HOST_BINARY).is_file())
    }

    fn picker_guard_epoch(&mut self) -> Option<auto_translation::GuardEpoch> {
        if !self.auto_translation.enabled() {
            return None;
        }
        let status = self.update_auto_session(Self::capture_available())?;
        let epoch = auto_translation::GuardEpoch::ready(&status, self.engine_generation)?;
        let sys::LockState::Alive(owner) = sys::inspect_lock(self.engine_runtime().paths()) else {
            return None;
        };
        (owner.pid == epoch.pid && owner.ctime == epoch.creation_time).then_some(epoch)
    }

    fn update_auto_session(&mut self, available: bool) -> Option<EngineStatus> {
        let runtime = self.engine_runtime();
        if !available || self.stopping_engine() || !self.owns_engine(&runtime) {
            self.auto_translation.update_session(None, BTreeSet::new());
            return None;
        }
        let mut scope = BTreeSet::new();
        if let Some(inventory) = &self.inventory {
            let mut excluded = BTreeSet::new();
            for group in &inventory.groups {
                let target = if group.selected && group.channels.language {
                    &mut scope
                } else {
                    &mut excluded
                };
                target.extend(
                    group
                        .files
                        .iter()
                        .flat_map(|file| file.match_names.iter().cloned()),
                );
            }
            scope.retain(|effect| !excluded.contains(effect));
        }
        let backend = RustGuardBackend::new(&self.root);
        let status = (!scope.is_empty())
            .then(|| backend.status().ok().flatten())
            .flatten()
            .filter(|status| status.mode == "on" && !status.session_lost);
        let host = status
            .as_ref()
            .and_then(|status| status.host.as_ref())
            .and_then(|target| {
                hosts::discover().ok()?.into_iter().find(|host| {
                    host.pid == target.pid
                        && host.creation_time == target.ctime
                        && sys::normalize_image(&host.image.to_string_lossy())
                            == sys::normalize_image(&target.image)
                        && host.editor_visible
                })
            });
        let bound = host.is_some();
        self.auto_translation.update_session(host, scope);
        status.filter(|_| bound)
    }

    fn capture_poll(&mut self, history: bool) -> Result<Value, Error> {
        let available = Self::capture_available();
        if self.auto_translation.tracks_session() {
            self.update_auto_session(available);
            let diag = self
                .engine_runtime()
                .paths()
                .out
                .join("label_diagnostics.json");
            if self.auto_translation.tick(
                &self.root,
                &mut self.dictionary,
                || self.translation.resolved_config(),
                &diag,
            )? {
                self.reload_active_engine()?;
            }
        }
        let mut view = self.auto_translation.view(available);
        if history {
            view["history"] = json!(self.dictionary.store()?.auto_history());
        }
        Ok(view)
    }

    fn owns_engine(&self, runtime: &GuardRuntime) -> bool {
        live_engine::GuardPackage::directory()
            .is_some_and(|directory| live_engine::owns_runtime(runtime.paths(), &directory))
    }

    fn check_engine_version(&self, version: &str) -> Result<(), Error> {
        if self
            .version
            .as_deref()
            .is_some_and(|current| current != version)
            && (self.engine_job.is_some() || self.owns_engine(&self.engine_runtime()))
        {
            return Err(Error::Input("请先停止引擎，再切换 AE 版本"));
        }
        Ok(())
    }

    fn engine_start(&mut self, reconnect_target: Option<HostIdentity>) -> Result<(), Error> {
        self.check_engine_start_allowed()?;
        let root = &self.root;
        let dictionary = &mut self.dictionary;
        if let Some(mut ready) = engine_start::prepare(
            root,
            self.inventory.as_ref(),
            reconnect_target,
            |inventory| live_engine::publish(root, inventory, dictionary.store()?),
            &CancellationToken::default(),
        )? {
            match ready.submit(&self.root, self.inventory.as_ref(), self.engine_generation) {
                Ok(receipt) => self.accept_engine_start(receipt),
                Err(error) => {
                    if let Some(guard) = ready.launched {
                        let _ = guard.stop();
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn check_engine_start_allowed(&mut self) -> Result<(), Error> {
        if self.stopping_engine() {
            return Err(Error::Input("引擎正在恢复原文，请稍候"));
        }
        if self.engine_job.is_some() {
            return Err(Error::Input("引擎正在启动，请稍候"));
        }
        self.stop_error = None;
        self.start_error = None;
        self.last_start = None;
        Ok(())
    }

    fn start_engine_async(&mut self, show_error: bool) -> Result<(), Error> {
        self.queue_engine_start(show_error, None, None)
    }

    fn queue_engine_start(
        &mut self,
        show_error: bool,
        launched: Option<engine_start::LaunchedGuard>,
        reconnect_target: Option<HostIdentity>,
    ) -> Result<(), Error> {
        self.check_engine_start_allowed()?;
        let root = self.root.clone();
        let store_path = self.dictionary.path.clone();
        let inventory = self.inventory.clone();
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        let worker_target = reconnect_target.clone();
        let (send, result) = std::sync::mpsc::channel();
        let started = thread::Builder::new()
            .name("aelocalizer-start".into())
            .spawn(move || {
                let outcome = engine_start::prepare(
                    &root,
                    inventory.as_ref(),
                    worker_target,
                    |inventory| {
                        live_engine::publish(&root, inventory, &DictStore::load(&store_path)?)
                    },
                    &worker_cancel,
                );
                if let Err(std::sync::mpsc::SendError(Ok(Some(ready)))) = send.send(outcome)
                    && let Some(guard) = ready.launched
                {
                    let _ = guard.stop();
                }
            });
        if let Err(error) = started {
            self.cleanup_unsubmitted_guard(launched);
            return Err(error.into());
        }
        self.engine_job = Some(EngineJob::Start(StartJob {
            result,
            cancel,
            next: AfterStart::None,
            show_error,
            launched,
            reconnect_target,
        }));
        Ok(())
    }

    fn accept_engine_start(&mut self, receipt: engine_start::StartReceipt) {
        self.engine_generation = receipt.generation;
        self.last_start = Some(receipt);
        self.engine_requested = true;
        self.failed_reconnects.clear();
    }

    fn background_restore_enabled(&self) -> bool {
        settings::get(&self.root, "background_on_ae_startup") == Some(json!(true))
    }

    fn restore_engine(&mut self, asynchronous: bool) -> Value {
        if self.background_restore_enabled() {
            self.engine_requested = true;
            self.poll_engine(asynchronous, None)
        } else {
            self.engine_view()
        }
    }

    fn poll_engine(&mut self, background: bool, discovered: Option<&[hosts::AeHost]>) -> Value {
        if !self.engine_requested || self.engine_job.is_some() {
            return self.engine_view();
        }
        let observation = self.observe_engine();
        let status = observation.status.as_ref().ok().and_then(Option::as_ref);
        let Some(next) = self.reconnect_target(status, discovered) else {
            return self.format_engine_view(observation);
        };
        let connected = if background {
            self.queue_engine_start(false, None, Some(next.clone()))
        } else {
            self.engine_start(Some(next.clone()))
        };
        if connected.is_err() {
            self.record_reconnect_failure(&next);
        }
        self.engine_view()
    }

    fn reconnect_target(
        &mut self,
        status: Option<&EngineStatus>,
        discovered: Option<&[hosts::AeHost]>,
    ) -> Option<HostIdentity> {
        if let Some(status) = status {
            if status.mode == "stop" || status.pending {
                return None;
            }
            if !status.session_lost
                && let Some(host) = &status.host
                && engine_start::target_is_live(host, discovered)
            {
                self.failed_reconnects.remove(&(host.pid, host.ctime));
                return None;
            }
            if self
                .last_start
                .as_ref()
                .is_some_and(|start| start.awaiting_ack(status, discovered))
            {
                return None;
            }
        }
        let inventory = self.inventory.as_ref();
        let target = if let Some(hosts) = discovered {
            engine_start::target_among(hosts, inventory, status)
        } else {
            engine_start::target(inventory, status)
        };
        let target = target.ok()?;
        let now = Instant::now();
        self.failed_reconnects.retain(|_, until| *until > now);
        (!self
            .failed_reconnects
            .contains_key(&(target.pid, target.ctime)))
        .then_some(target)
    }

    fn record_reconnect_failure(&mut self, target: &HostIdentity) {
        self.failed_reconnects.insert(
            (target.pid, target.ctime),
            Instant::now() + Duration::from_secs(8),
        );
    }

    fn rescue_host(&self) -> Result<Option<hosts::AeHost>, Error> {
        let runtime = self.engine_runtime();
        let live = hosts::discover()?;
        if self.owns_engine(&runtime) {
            let backend = RustGuardBackend::new(&self.root);
            if let Some(target) = backend
                .status()
                .map_err(|error| Error::Engine(error.to_string()))?
                .and_then(|status| status.host)
            {
                return Ok(live.into_iter().find(|host| {
                    host.pid == target.pid
                        && host.creation_time == target.ctime
                        && sys::normalize_image(&host.image.to_string_lossy())
                            == sys::normalize_image(&target.image)
                }));
            }
        }
        let install = self.current_install()?;
        let Some(image) = maintenance::installed_exe(&install.root) else {
            return Ok(None);
        };
        let path = sys::normalize_image(&image.to_string_lossy());
        let mut candidates = live
            .into_iter()
            .filter(|host| sys::normalize_image(&host.image.to_string_lossy()) == path);
        let first = candidates.next();
        if candidates.next().is_some() {
            return Err(Error::Input("当前版本运行了多个 AE 实例，无法唯一确定目标"));
        }
        Ok(first)
    }

    fn prepare_rescue(&mut self) -> Result<Value, Error> {
        self.rescue_target = None;
        let Some(host) = self.rescue_host()? else {
            return Ok(json!({"message": "当前版本没有可处理的 AE 实例"}));
        };
        let token = uuid::Uuid::new_v4().to_string();
        let message = format!(
            "停止汉化并结束 AE {}（进程 {}）？强制结束会丢失该实例未保存的改动。",
            host.version.as_deref().unwrap_or(""),
            host.pid
        );
        let result =
            json!({"targetToken":token,"pid":host.pid,"version":host.version,"message":message});
        self.rescue_target = Some((token, host));
        Ok(result)
    }

    fn dismiss_ae_dialogs(&self) -> Result<Value, Error> {
        let Some(host) = self.rescue_host()? else {
            return Ok(json!({"processed":0,"manual":0,"message":"当前版本没有可处理的 AE 实例"}));
        };
        let result = hosts::rescue::dismiss(&host)?;
        let message = if result.manual > 0 {
            format!(
                "已关闭 {} 个对话框，另有 {} 个需在 AE 中处理",
                result.processed, result.manual
            )
        } else if result.processed == 0 {
            "没有可关闭的 AE 对话框".to_owned()
        } else {
            format!("已关闭 {} 个 AE 对话框", result.processed)
        };
        Ok(
            json!({"processed":result.processed,"manual":result.manual,"pid":host.pid,"message":message}),
        )
    }

    fn stop_and_end_ae(&mut self, token: &str) -> Result<Value, Error> {
        let (_, target) = self
            .rescue_target
            .take()
            .filter(|(expected, _)| expected == token)
            .ok_or(Error::Input("请先确认要结束的 AE 实例"))?;
        if self.stopping_engine() {
            return Err(Error::Input("引擎正在恢复原文，请稍候"));
        }
        if self.engine_job.is_some() {
            return Err(Error::Input("引擎正在启动，请稍候"));
        }
        if self.rescue_host()?.is_none_or(|live| {
            target.pid != live.pid
                || target.creation_time != live.creation_time
                || target.image != live.image
        }) {
            return Err(Error::Input("AE 实例已变更，请重新确认"));
        }
        let runtime = self.engine_runtime();
        let owned = self.owns_engine(&runtime);
        let legacy = settings::legacy_peer(&self.root).map(|root| GuardRuntime::new(root, None));
        if legacy
            .as_ref()
            .is_some_and(|peer| sys::runtime_in_use(peer.paths()))
            || (!owned && sys::runtime_in_use(runtime.paths()))
        {
            return Err(Error::Input("请先在正在运行的工作台中停止 AE 汉化引擎"));
        }
        self.engine_requested = false;
        self.failed_reconnects.clear();
        self.auto_translation.reset();
        let pid = target.pid;
        let (send, result) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("aelocalizer-rescue".into())
            .spawn(move || {
                let result = (|| {
                    if owned {
                        runtime.stop(Duration::from_secs(40)).map_err(|error| {
                            Error::Engine(format!("Rust 引擎停止失败：{error}"))
                        })?;
                    }
                    if sys::runtime_in_use(runtime.paths())
                        || legacy
                            .as_ref()
                            .is_some_and(|peer| sys::runtime_in_use(peer.paths()))
                    {
                        return Err(Error::Input("无法确认引擎已经停止"));
                    }
                    hosts::rescue::end(&target)
                        .map_err(|error| Error::Engine(format!("结束 AE 失败：{error}")))
                })();
                let _ = send.send(result);
            })?;
        self.engine_job = Some(EngineJob::Stop {
            result,
            rescue_pid: Some(pid),
        });
        self.stop_error = None;
        self.rescue_result = None;
        Ok(self.engine_view())
    }

    fn engine_stop(&mut self) -> Result<Value, Error> {
        self.request_engine_stop()?;
        while self.engine_job.is_some() {
            self.finish_engine_job(true);
        }
        if let Some(error) = &self.stop_error {
            return Err(Error::Engine(error.clone()));
        }
        let mut view = self.engine_view();
        view["message"] = json!("引擎已停止");
        Ok(view)
    }

    fn engine_stop_async(&mut self) -> Result<Value, Error> {
        self.request_engine_stop()?;
        Ok(self.engine_view())
    }

    fn request_engine_stop(&mut self) -> Result<(), Error> {
        self.engine_requested = false;
        self.restore_after_scan = false;
        self.start_channels_after_scan = false;
        self.failed_reconnects.clear();
        self.auto_translation.reset();
        match self.engine_job.as_mut() {
            Some(EngineJob::Start(job)) => {
                job.next = AfterStart::Stop;
                job.cancel.cancel();
                return Ok(());
            }
            Some(EngineJob::Stop { .. }) => return Ok(()),
            None => {}
        }
        self.begin_engine_stop()
    }

    fn begin_engine_stop(&mut self) -> Result<(), Error> {
        self.stop_error = None;
        let runtime = self.engine_runtime();
        if self.owns_engine(&runtime) {
            let (send, result) = std::sync::mpsc::channel();
            thread::Builder::new()
                .name("aelocalizer-stop".into())
                .spawn(move || {
                    let result = runtime
                        .stop(Duration::from_secs(40))
                        .map(|_| ())
                        .map_err(|error| Error::Engine(format!("Rust 引擎停止失败：{error}")));
                    let _ = send.send(result);
                })?;
            self.engine_job = Some(EngineJob::Stop {
                result,
                rescue_pid: None,
            });
        }
        Ok(())
    }

    fn stopping_engine(&self) -> bool {
        matches!(
            self.engine_job,
            Some(
                EngineJob::Stop { .. }
                    | EngineJob::Start(StartJob {
                        next: AfterStart::Stop,
                        ..
                    })
            )
        )
    }

    fn publish_engine_dictionary(&mut self) -> Result<(), Error> {
        let inventory = self
            .inventory
            .as_ref()
            .ok_or(Error::Input("请先扫描插件"))?;
        live_engine::publish(&self.root, inventory, self.dictionary.store()?)
    }

    fn reload_active_engine(&mut self) -> Result<(), Error> {
        if let Some(job) = self.engine_job.as_mut() {
            if let EngineJob::Start(job) = job
                && matches!(job.next, AfterStart::None | AfterStart::Refresh)
            {
                // A pending startup may still be publishing the old selection and dictionary.
                job.next = AfterStart::Refresh;
                job.cancel.cancel();
            }
            return Ok(());
        }
        if !self.owns_engine(&self.engine_runtime()) {
            return Ok(());
        }
        let backend = RustGuardBackend::new(&self.root);
        let status = backend
            .status()
            .map_err(|error| Error::Engine(error.to_string()))?;
        if let Some(status) = status.as_ref().filter(|status| status.mode != "stop")
            && let Some(identity) = status.host.as_ref()
        {
            self.publish_engine_dictionary()?;
            self.engine_generation = engine_start::request_channels(
                &backend,
                identity,
                self.channel_all_state(),
                self.engine_generation.max(status.generation),
            )?;
        }
        Ok(())
    }

    fn finish_engine_job(&mut self, wait: bool) {
        let Some(job) = self.engine_job.take() else {
            return;
        };
        match job {
            EngineJob::Start(start) => {
                let Some(mut outcome) = engine_job_reply(&start.result, wait, "引擎启动任务已中断")
                else {
                    self.engine_job = Some(EngineJob::Start(start));
                    return;
                };
                let launched = outcome
                    .as_mut()
                    .ok()
                    .and_then(Option::as_mut)
                    .and_then(|ready| ready.launched.take())
                    .or(start.launched);
                match start.next {
                    AfterStart::Stop => {
                        // The worker can have launched a guard without submitting channels.
                        self.stop_error = self
                            .begin_engine_stop()
                            .err()
                            .map(|error| error.to_string());
                    }
                    AfterStart::Abort => self.cleanup_unsubmitted_guard(launched),
                    AfterStart::Refresh => {
                        if let Err(error) = self.queue_engine_start(
                            start.show_error,
                            launched,
                            start.reconnect_target.clone(),
                        ) {
                            if let Some(target) = &start.reconnect_target {
                                self.record_reconnect_failure(target);
                            }
                            if start.show_error {
                                self.start_error = Some(error.to_string());
                            }
                        }
                    }
                    AfterStart::None => {
                        let submitted = outcome.and_then(|ready| {
                            ready
                                .map(|mut ready| {
                                    ready.submit(
                                        &self.root,
                                        self.inventory.as_ref(),
                                        self.engine_generation,
                                    )
                                })
                                .transpose()
                        });
                        match submitted {
                            Ok(Some(receipt)) => self.accept_engine_start(receipt),
                            result => {
                                if let Err(error) = result {
                                    if let Some(target) = &start.reconnect_target {
                                        self.record_reconnect_failure(target);
                                    }
                                    if start.show_error {
                                        self.start_error = Some(error.to_string());
                                    }
                                }
                                self.cleanup_unsubmitted_guard(launched);
                            }
                        }
                    }
                }
            }
            EngineJob::Stop { result, rescue_pid } => {
                let Some(outcome) = engine_job_reply(&result, wait, "引擎停止任务已中断")
                else {
                    self.engine_job = Some(EngineJob::Stop { result, rescue_pid });
                    return;
                };
                self.stop_error = outcome.err().map(|error| error.to_string());
                if let Some(pid) = rescue_pid {
                    self.rescue_result = Some(json!({
                        "ok": self.stop_error.is_none(), "pid": pid,
                        "message": self.stop_error.as_deref().unwrap_or("引擎已停止，AE 已结束"),
                    }));
                }
            }
        }
    }

    fn cleanup_unsubmitted_guard(&mut self, launched: Option<engine_start::LaunchedGuard>) {
        let Some(guard) = launched else {
            return;
        };
        let worker_guard = guard.clone();
        let (send, result) = std::sync::mpsc::channel();
        match thread::Builder::new()
            .name("aelocalizer-stop".into())
            .spawn(move || {
                let _ = send.send(worker_guard.stop());
            }) {
            Ok(_) => {
                self.engine_job = Some(EngineJob::Stop {
                    result,
                    rescue_pid: None,
                })
            }
            Err(_) => self.stop_error = guard.stop().err().map(|error| error.to_string()),
        }
    }

    pub(crate) fn drain_engine_job(&mut self) {
        if let Some(EngineJob::Start(start)) = self.engine_job.as_mut()
            && start.next != AfterStart::Stop
        {
            start.next = AfterStart::Abort;
            start.cancel.cancel();
        }
        while self.engine_job.is_some() {
            self.finish_engine_job(true);
        }
    }

    fn engine_view(&mut self) -> Value {
        self.finish_engine_job(false);
        self.engine_status_view()
    }

    fn engine_status_view(&self) -> Value {
        self.format_engine_view(self.observe_engine())
    }

    fn observe_engine(&self) -> EngineObservation {
        let runtime = self.engine_runtime();
        let available = live_engine::GuardPackage::directory()
            .is_some_and(|dir| dir.join(aelocalizer_guard_runtime::HOST_BINARY).is_file());
        let owned = self.owns_engine(&runtime);
        let runtime_phase = if owned {
            runtime.snapshot().phase
        } else {
            RuntimePhase::Stopped
        };
        let status = if owned {
            RustGuardBackend::new(&self.root).status()
        } else {
            Ok(None)
        };
        EngineObservation {
            available,
            owned,
            runtime_phase,
            status,
        }
    }

    fn format_engine_view(&self, observation: EngineObservation) -> Value {
        let (effect, language) = self.channel_all_state();
        let (effect_switch, language_switch) = self.channel_switch_state();
        let profile = self.root.join("engine_dict");
        let EngineObservation {
            available,
            owned,
            runtime_phase,
            status,
        } = observation;
        let empty_summary = if available {
            "汉化引擎未启动".to_owned()
        } else {
            "便携包缺少 Rust 引擎".to_owned()
        };
        let (running, confirmed, busy, summary, effect_status, language_status, protocol, error) =
            match status {
                Ok(Some(status)) => (
                    true,
                    status.running()
                        && !status.pending
                        && status.applied_gen >= self.engine_generation
                        && (!language || status.language_ready)
                        && (!effect || status.extra["title_ready"] == true),
                    status.pending || status.generation < self.engine_generation,
                    status.summary(),
                    effect_channel_status(&status, effect, self.engine_generation),
                    if language
                        && status.language_ready
                        && !status.pending
                        && status.applied_gen >= self.engine_generation
                    {
                        "参数名与下拉值：已就绪".to_owned()
                    } else if language {
                        "参数名与下拉值：等待引擎确认".to_owned()
                    } else {
                        String::new()
                    },
                    status.protocol,
                    status.error.unwrap_or_default(),
                ),
                Ok(None) => (
                    owned,
                    false,
                    false,
                    empty_summary.clone(),
                    if effect {
                        "效果名通道：设置为开，等待引擎".to_owned()
                    } else {
                        String::new()
                    },
                    if language {
                        "参数名与下拉值：设置为开，等待引擎".to_owned()
                    } else {
                        String::new()
                    },
                    String::new(),
                    String::new(),
                ),
                Err(error) => (
                    owned,
                    false,
                    false,
                    format!("引擎状态不可读：{error}"),
                    String::new(),
                    String::new(),
                    String::new(),
                    error.to_string(),
                ),
            };
        let stopping = self.stopping_engine();
        let starting = !stopping && matches!(self.engine_job, Some(EngineJob::Start(_)));
        json!({
            "session": {
                "running": running,
                "confirmed": confirmed && self.engine_job.is_none(),
                "busy": busy || self.engine_job.is_some(),
                "starting": starting,
                "stopping": stopping,
                "summary": if stopping { "正在恢复原文".to_owned() }
                    else if starting { "正在启动汉化引擎…".to_owned() } else { summary },
                "startError": self.start_error,
                "stopError": self.stop_error,
                "effectRequested": effect_switch,
                "effectStatus": if stopping { "" } else { &effect_status },
                "languageRequested": language_switch,
                "languageStatus": if stopping { "" } else { &language_status },
            },
            "rescueResult": self.rescue_result,
            "startTiming": self.last_start.as_ref().map(|start| &start.timing),
            "backend": RustGuardBackend::new(&self.root).name(),
            "available": available,
            "runtimePhase": runtime_phase.as_str(),
            "protocol": protocol,
            "error": error,
            "profileDir": profile.to_string_lossy(),
            "dictDiag": self.start_error.as_deref().unwrap_or_default(),
            "fixerInstalled": self
                .current_install()
                .is_ok_and(|install| maintenance::fixer_installed(&install.root)),
        })
    }

    fn channel_all_state(&self) -> (bool, bool) {
        engine_start::requested_channels(self.inventory.as_ref())
    }

    fn channel_switch_state(&self) -> (bool, bool) {
        match self
            .inventory
            .as_ref()
            .map(|inventory| inventory.groups.as_slice())
        {
            Some(groups) if !groups.is_empty() => (
                groups.iter().all(|group| group.channels.effect),
                groups.iter().all(|group| group.channels.language),
            ),
            _ => (
                self.pending_channels.effect.unwrap_or_default(),
                self.pending_channels.language.unwrap_or_default(),
            ),
        }
    }

    fn set_channel_auto(&mut self, kind: &str, on: bool) -> Result<Value, Error> {
        let mut changes = ChannelSwitches::default();
        match kind {
            "effect" => changes.effect = Some(on),
            "lang" | "param" | "enum" => changes.language = Some(on),
            _ => return Ok(self.engine_view()),
        }
        if self.inventory.is_none() {
            self.pending_channels.effect = changes.effect.or(self.pending_channels.effect);
            self.pending_channels.language = changes.language.or(self.pending_channels.language);
            self.start_channels_after_scan |= on;
            return Ok(self.engine_view());
        }
        self.update_selection(|inventory| {
            changes.apply(inventory);
            Ok(())
        })?;
        self.start_for_channel_switches(changes)?;
        Ok(self.engine_status_view())
    }

    fn start_for_channel_switches(&mut self, changes: ChannelSwitches) -> Result<bool, Error> {
        let (effect, language) = self.channel_all_state();
        if ((effect && changes.effect == Some(true))
            || (language && changes.language == Some(true)))
            && self.engine_job.is_none()
            && !self.owns_engine(&self.engine_runtime())
        {
            self.start_engine_async(true)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn enable_runtime_selection(&mut self, enable_channels: bool) -> Result<Value, Error> {
        self.update_selection(|inventory| {
            inventory.select_third_party();
            if enable_channels {
                inventory.set_all_channels(true, true);
            }
            Ok(())
        })?;
        self.start_for_channel_switches(ChannelSwitches {
            effect: Some(true),
            language: Some(true),
        })?;
        let mut view = self.engine_status_view();
        view["message"] = json!(if enable_channels {
            "已勾选第三方插件并开启全部通道"
        } else {
            "已勾选第三方插件"
        });
        Ok(view)
    }

    fn preflight(&mut self) -> Vec<Value> {
        let entries = self
            .dictionary
            .store()
            .map(|store| store.resolve().len())
            .unwrap_or(0);
        let Some(inventory) = &self.inventory else {
            return vec![json!({
                "ok": false, "warn": false,
                "label": "尚未扫描", "detail": "请先扫描插件",
            })];
        };
        let selected: Vec<_> = inventory
            .groups
            .iter()
            .filter(|group| group.selected)
            .collect();
        let files: usize = selected.iter().map(|group| group.files.len()).sum();
        let available = Self::capture_available();
        let fixer_needed = inventory
            .ae_version
            .parse::<u16>()
            .is_ok_and(|year| year >= 2026);
        let fixer_installed = maintenance::fixer_installed(&inventory.ae_root);
        let fixer_detail = if fixer_installed {
            "已安装 UTF-8 修复层"
        } else if fixer_needed {
            "未安装修复层，插件自带的中文参数名和下拉值可能显示乱码"
        } else {
            "当前 AE 版本无需 UTF-8 修复层"
        };
        let (modules_ok, modules_detail, module_action) =
            match maintenance::installed_exe(&inventory.ae_root) {
                None => (false, "找不到 AfterFX.exe".into(), ""),
                Some(image) => {
                    match maintenance::inspect_modules(&self.root, &inventory.ae_version, &image) {
                        Ok(true) => (true, "AfterFX.exe / FLT.dll 与当前版本基线一致".into(), ""),
                        Ok(false) => (
                            true,
                            "当前版本尚无基线，启动引擎时将进行首次校验".into(),
                            "",
                        ),
                        Err(error) => (false, error.to_string(), "engine-retrust"),
                    }
                }
            };
        vec![
            json!({
                "ok": !selected.is_empty(), "warn": false,
                "label": "已勾选插件",
                "detail": format!("{} 组 / {} 个文件", selected.len(), files),
            }),
            json!({
                "ok": true, "warn": false,
                "label": "词典条目", "detail": format!("{entries} 条生效"),
            }),
            json!({
                "ok": available,
                "warn": !available,
                "label": "汉化引擎",
                "detail": "解压完整便携包后可启动引擎",
            }),
            json!({
                "ok": !fixer_needed || fixer_installed, "warn": fixer_needed && !fixer_installed,
                "label": "UTF-8 修复层", "detail": fixer_detail,
                "action": if fixer_needed && !fixer_installed { "engine-fixer-install" } else { "" },
            }),
            json!({
                "ok": modules_ok, "warn": !modules_ok,
                "label": "AE 模块校验", "detail": modules_detail, "action": module_action,
            }),
        ]
    }

    fn current_install(&self) -> Result<&AeInstall, Error> {
        self.current_version()
            .and_then(|version| {
                self.installs
                    .iter()
                    .find(|install| install.version == version)
            })
            .ok_or(Error::Input("未检测到 After Effects"))
    }

    fn change_fixer(&self, install_fixer: bool) -> Result<Value, Error> {
        let install = self.current_install()?;
        let message = if install_fixer {
            if maintenance::install_fixer(&self.root, &install.root)? {
                "已从备份安装 UTF-8 修复层，请重新启动 AE"
            } else {
                "UTF-8 修复层已安装"
            }
        } else if maintenance::remove_fixer(&self.root, &install.root)? {
            "已移除并备份 UTF-8 修复层，请重新启动 AE"
        } else {
            "UTF-8 修复层未安装"
        };
        Ok(json!({ "message": message }))
    }

    fn launch_ae(&mut self) -> Result<Value, Error> {
        let install = self.current_install()?;
        let exe =
            maintenance::installed_exe(&install.root).ok_or(Error::Input("未找到 AfterFX.exe"))?;
        std::process::Command::new(&exe)
            .spawn()
            .map_err(Error::Io)?;
        Ok(json!({ "message": format!("已启动 After Effects {}", install.version) }))
    }

    fn diagnostic(&mut self) -> Value {
        let mut lines = vec![
            format!("AeLocalizer {}", updater::APP_VERSION),
            format!("数据目录: {}", self.root.display()),
            "运行时: Rust 服务".to_owned(),
        ];
        if !self.installs.is_empty() {
            let versions: Vec<_> = self
                .installs
                .iter()
                .map(|install| install.version.as_str())
                .collect();
            lines.push(format!(
                "检测到 {} 个 After Effects（{}）",
                self.installs.len(),
                versions.join(", ")
            ));
        }
        let selected = self.version.clone().or_else(|| {
            settings::get(&self.root, "ae_version")
                .and_then(|value| value.as_str().map(str::to_owned))
        });
        lines.push(format!(
            "选定 AE: {}",
            selected.unwrap_or_else(|| "未选".to_owned())
        ));
        let host_versions = hosts::discover().map(|hosts| {
            hosts
                .into_iter()
                .map(|host| host.version.unwrap_or_else(|| "未知版本".into()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join("、")
        });
        match host_versions.as_deref() {
            Ok("") => lines.push("运行 AE: 未运行".into()),
            Ok(versions) => lines.push(format!("运行 AE: {versions}")),
            Err(error) => lines.push(format!("运行 AE: 检测失败（{error}）")),
        }
        let engine = self.engine_status_view();
        let session = &engine["session"];
        if let Some(status) = session["summary"].as_str() {
            lines.push(format!("运行状态: {status}"));
        }
        if let Some(status) = session["languageStatus"]
            .as_str()
            .filter(|status| !status.is_empty())
        {
            lines.push(status.to_owned());
        }
        if let Ok(store) = self.dictionary.store() {
            lines.push(format!("词典生效条目: {}", store.resolve().len()));
        }
        lines.push(format!(
            "AI 缓存: {} 条",
            aelocalizer_translation::Cache::open(self.root.join("ai-cache.json")).len()
        ));
        json!({ "text": lines.join("\n") })
    }

    fn name_stats(&mut self) -> String {
        let Some(inventory) = &self.inventory else {
            return String::new();
        };
        let Ok(store) = self.dictionary.store() else {
            return String::new();
        };
        names::editor_rows(inventory, store)
            .map(|rows| names::stats(&rows).summary())
            .unwrap_or_default()
    }

    fn selection_path(&self, inventory: &Inventory) -> PathBuf {
        self.root
            .join(format!("selection-{}.json", inventory.ae_version))
    }
}

fn engine_job_reply<T>(
    result: &Receiver<Result<T, Error>>,
    wait: bool,
    disconnected: &'static str,
) -> Option<Result<T, Error>> {
    if wait {
        return Some(result.recv().unwrap_or(Err(Error::Input(disconnected))));
    }
    match result.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Disconnected) => Some(Err(Error::Input(disconnected))),
        Err(TryRecvError::Empty) => None,
    }
}

fn known_names(inventory: Option<&Inventory>) -> BTreeSet<&str> {
    inventory
        .into_iter()
        .flat_map(|inventory| &inventory.groups)
        .flat_map(|group| &group.files)
        .map(|file| file.display_name.trim())
        .filter(|name| !name.is_empty())
        .collect()
}

fn host_state() -> Value {
    host_state_view(hosts::discover())
}

fn host_state_view(hosts: std::io::Result<Vec<hosts::AeHost>>) -> Value {
    match hosts {
        Ok(found) => json!({
            "hosts": found.into_iter().map(|host| json!({
                "pid": host.pid,
                "image": host.image,
                "creationTime": host.creation_time.to_string(),
                "version": host.version,
                "editorVisible": host.editor_visible,
                "foreground": host.foreground,
            })).collect::<Vec<_>>(),
        }),
        Err(error) => json!({ "hosts": [], "error": error.to_string() }),
    }
}

fn effect_channel_status(status: &EngineStatus, enabled: bool, generation: u64) -> String {
    let title_phase = status.extra.get("title_phase").and_then(Value::as_str);
    if let Some(error) = status
        .extra
        .get("title_error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        return format!("效果名通道：{error}");
    }
    if status.pending || status.applied_gen < generation {
        return if enabled {
            "效果名通道正在开启"
        } else {
            "正在恢复效果原名"
        }
        .to_owned();
    }
    match (enabled, title_phase) {
        (true, _) if status.extra.get("title_ready").and_then(Value::as_bool) == Some(true) => {
            "效果名通道已就绪"
        }
        (true, Some("unsupported")) => "当前 AE 构建不支持效果名汉化，已保留原名",
        (true, _) => "效果名通道：等待引擎确认",
        (false, _) => "",
    }
    .to_owned()
}

/// Runs one JSON command line and returns the documented `{ok, data|error}` envelope.
pub fn execute(app: &mut Workbench, line: &str) -> String {
    let report = match serde_json::from_str::<Command>(line) {
        Ok(command) => match app.handle(command) {
            Ok(data) => json!({ "ok": true, "data": data }),
            Err(error) => json!({ "ok": false, "error": error.to_string() }),
        },
        Err(error) => json!({ "ok": false, "error": format!("无法解析命令：{error}") }),
    };
    report.to_string()
}
