use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use aelocalizer_guard_runtime::sys;
use aelocalizer_platform::{settings, startup, updater};
use serde_json::{Map, Value, json};

const VALID_THEMES: [&str; 3] = ["light", "dark", "system"];
const VALID_ACCENTS: [&str; 6] = ["blue", "violet", "teal", "amber", "rose", "slate"];
const VALID_DENSITY: [&str; 3] = ["compact", "normal", "relaxed"];
const VALID_FONT_SCALE: [&str; 3] = ["small", "normal", "large"];

struct Appearance {
    theme: String,
    accent: String,
    density: String,
    font_scale: String,
    ui_font: String,
    text_color: String,
    reduce_motion: bool,
    plate: f64,
    auto_scan: bool,
}

impl Appearance {
    fn load(root: &Path) -> Self {
        let saved = settings::load(root);
        let text = |key: &str| {
            saved
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let theme = text("ui_theme");
        let accent = text("accent_key");
        let density = text("density");
        let font_scale = text("font_scale");
        let ui_font = text("ui_font");
        let text_color = text("text_color").to_ascii_lowercase();
        Self {
            theme: pick(theme, &VALID_THEMES, "light"),
            accent: pick(accent, &VALID_ACCENTS, "blue"),
            density: pick(density, &VALID_DENSITY, "normal"),
            font_scale: pick(font_scale, &VALID_FONT_SCALE, "normal"),
            ui_font: ui_font.chars().take(64).collect(),
            text_color: if valid_text_color(&text_color) {
                text_color
            } else {
                String::new()
            },
            reduce_motion: saved
                .get("reduce_motion")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            plate: saved
                .get("plate")
                .and_then(Value::as_f64)
                .filter(|plate| (0.0..=1.0).contains(plate))
                .unwrap_or(0.85),
            auto_scan: saved
                .get("auto_scan")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }
    }

    fn values(&self) -> Map<String, Value> {
        Map::from_iter([
            ("ui_theme".to_owned(), json!(self.theme)),
            ("accent_key".to_owned(), json!(self.accent)),
            ("density".to_owned(), json!(self.density)),
            ("font_scale".to_owned(), json!(self.font_scale)),
            ("ui_font".to_owned(), json!(self.ui_font)),
            ("text_color".to_owned(), json!(self.text_color)),
            ("reduce_motion".to_owned(), json!(self.reduce_motion)),
            ("plate".to_owned(), json!(self.plate)),
            ("auto_scan".to_owned(), json!(self.auto_scan)),
        ])
    }

    fn view(&self) -> Value {
        json!({
            "theme": self.theme,
            "accent": self.accent,
            "density": self.density,
            "fontScale": self.font_scale,
            "uiFont": self.ui_font,
            "textColor": self.text_color,
            "reduceMotion": self.reduce_motion,
            "plate": self.plate,
            "autoScan": self.auto_scan,
        })
    }
}

fn pick(value: String, valid: &[&str], fallback: &str) -> String {
    if valid.contains(&value.as_str()) {
        value
    } else {
        fallback.to_owned()
    }
}

fn valid_text_color(value: &str) -> bool {
    let Some(digits) = value.strip_prefix('#') else {
        return false;
    };
    matches!(digits.len(), 3 | 6) && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone)]
struct UpdateData {
    repository: String,
    state: String,
    text: String,
    latest: String,
    notes: String,
    download_url: String,
    sha256: String,
    file: String,
    progress: i64,
    exit_ready: bool,
}

impl UpdateData {
    fn load(root: &Path) -> Self {
        let stored = settings::get(root, "update_repository")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let repository = updater::normalize_github_repository(&stored)
            .ok()
            .filter(|repository| !repository.is_empty())
            .unwrap_or_else(|| updater::DEFAULT_UPDATE_REPOSITORY.to_owned());
        Self {
            repository,
            state: String::new(),
            text: String::new(),
            latest: String::new(),
            notes: String::new(),
            download_url: String::new(),
            sha256: String::new(),
            file: String::new(),
            progress: -1,
            exit_ready: false,
        }
    }

    fn busy(&self) -> bool {
        matches!(
            self.state.as_str(),
            "checking" | "downloading" | "installing"
        )
    }

    fn view(&self) -> Value {
        json!({
            "repository": self.repository,
            "state": self.state,
            "text": self.text,
            "latest": self.latest,
            "notes": self.notes,
            "progress": self.progress,
            "exitReady": self.exit_ready,
        })
    }

    fn clear_package(&mut self) {
        self.latest.clear();
        self.notes.clear();
        self.download_url.clear();
        self.sha256.clear();
        self.file.clear();
        self.progress = -1;
        self.exit_ready = false;
    }
}

pub struct SettingsUi {
    root: PathBuf,
    service_exe: PathBuf,
    update_client: Option<sys::HostIdentity>,
    appearance: Appearance,
    update: Arc<Mutex<UpdateData>>,
    update_busy: Arc<AtomicBool>,
}

impl SettingsUi {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            service_exe: std::env::current_exe().unwrap_or_default(),
            update_client: None,
            appearance: Appearance::load(root),
            update: Arc::new(Mutex::new(UpdateData::load(root))),
            update_busy: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_update_client(&mut self, client: Option<sys::HostIdentity>) {
        self.update_client = client;
    }

    pub fn snapshot(&self) -> Value {
        let update = self
            .update
            .lock()
            .map(|data| data.view())
            .unwrap_or(Value::Null);
        json!({
            "version": updater::APP_VERSION,
            "appearance": self.appearance.view(),
            "startupWithAe": self.startup_with_ae(),
            "cacheEntries": cache_entries(&self.root),
            "update": update,
        })
    }

    fn save(&self) -> bool {
        settings::merge(&self.root, &self.appearance.values())
    }

    fn update_snapshot(&self) -> Value {
        self.snapshot()
    }

    pub fn installing_update(&self) -> bool {
        self.update
            .lock()
            .is_ok_and(|data| data.state == "installing")
    }

    pub fn set_theme(&mut self, theme: &str) -> Value {
        if VALID_THEMES.contains(&theme) && theme != self.appearance.theme {
            self.appearance.theme = theme.to_owned();
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_accent(&mut self, accent: &str) -> Value {
        if VALID_ACCENTS.contains(&accent) && accent != self.appearance.accent {
            self.appearance.accent = accent.to_owned();
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_density(&mut self, density: &str) -> Value {
        if VALID_DENSITY.contains(&density) && density != self.appearance.density {
            self.appearance.density = density.to_owned();
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_font_scale(&mut self, scale: &str) -> Value {
        if VALID_FONT_SCALE.contains(&scale) && scale != self.appearance.font_scale {
            self.appearance.font_scale = scale.to_owned();
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_ui_font(&mut self, name: &str) -> Value {
        let name: String = name.trim().chars().take(64).collect();
        if name != self.appearance.ui_font {
            self.appearance.ui_font = name;
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_text_color(&mut self, color: &str) -> Value {
        let color = color.trim().to_ascii_lowercase();
        if !color.is_empty() && !valid_text_color(&color) {
            return self.update_snapshot();
        }
        if color != self.appearance.text_color {
            self.appearance.text_color = color;
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_reduce_motion(&mut self, enabled: bool) -> Value {
        if enabled != self.appearance.reduce_motion {
            self.appearance.reduce_motion = enabled;
            self.save();
        }
        self.update_snapshot()
    }

    pub fn set_plate(&mut self, plate: f64) -> Result<Value, crate::Error> {
        let plate = plate.clamp(0.0, 1.0);
        if !settings::put(&self.root, "plate", json!(plate)) {
            return Err(crate::Error::Input("保存底板透明度失败"));
        }
        self.appearance.plate = plate;
        Ok(self.update_snapshot())
    }

    pub fn reload_plate(&mut self) {
        self.appearance.plate = Appearance::load(&self.root).plate;
    }

    pub fn reset_appearance(&mut self) -> Value {
        self.appearance.accent = "blue".to_owned();
        self.appearance.density = "normal".to_owned();
        self.appearance.font_scale = "normal".to_owned();
        self.appearance.reduce_motion = false;
        self.appearance.plate = 0.85;
        self.save();
        self.update_snapshot()
    }

    pub fn auto_scan_enabled(&self) -> bool {
        self.appearance.auto_scan
    }

    pub fn set_auto_scan(&mut self, enabled: bool) -> Value {
        if enabled != self.appearance.auto_scan {
            self.appearance.auto_scan = enabled;
            self.save();
        }
        self.update_snapshot()
    }

    pub fn startup_with_ae(&self) -> bool {
        startup::is_enabled(&self.root, &self.service_exe)
    }

    pub fn set_startup_with_ae(&mut self, enabled: bool) -> Result<Value, String> {
        startup::set_enabled(&self.root, &self.service_exe, enabled)
            .map_err(|error| error.to_string())?;
        Ok(self.update_snapshot())
    }

    pub fn set_update_repository(&mut self, input: &str) -> Value {
        let result = updater::normalize_github_repository(input);
        let repository = match result {
            Ok(repository) if !repository.is_empty() => repository,
            Ok(_) => updater::DEFAULT_UPDATE_REPOSITORY.to_owned(),
            Err(error) => {
                let mut value = self.snapshot();
                value["valid"] = json!(false);
                value["message"] = json!(error.to_string());
                return value;
            }
        };
        let mut data = self.update.lock().expect("update lock");
        if data.busy() {
            drop(data);
            let mut value = self.snapshot();
            value["valid"] = json!(false);
            return value;
        }
        if repository != data.repository {
            data.repository = repository;
            data.state.clear();
            data.text.clear();
            data.clear_package();
            settings::put(&self.root, "update_repository", json!(data.repository));
        }
        drop(data);
        let mut value = self.update_snapshot();
        value["valid"] = json!(true);
        value
    }

    pub fn check_update(&self) -> Value {
        if self
            .update_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return self.update_snapshot();
        }
        let repository = {
            let mut data = self.update.lock().expect("update lock");
            data.clear_package();
            if data.repository.is_empty() {
                data.state = "error".into();
                data.text = "未配置更新源，请先添加 GitHub 仓库".into();
                drop(data);
                self.update_busy.store(false, Ordering::SeqCst);
                return self.update_snapshot();
            }
            data.state = "checking".into();
            data.text = "正在检查 GitHub Releases…".into();
            data.repository.clone()
        };
        let shared = Arc::clone(&self.update);
        let busy = Arc::clone(&self.update_busy);
        thread::spawn(move || {
            let result = updater::check_github_release(&repository, updater::APP_VERSION);
            if let Ok(mut data) = shared.lock() {
                match result {
                    Ok(info) => {
                        data.latest = info.latest.clone();
                        if info.has_update {
                            data.notes = info.notes;
                            data.download_url = info.download_url;
                            data.sha256 = info.sha256;
                            data.state = "available".into();
                            data.text = format!("发现新版本 v{}", info.latest);
                        } else {
                            data.state = "latest".into();
                            data.text = "已是最新版本".into();
                        }
                    }
                    Err(error) => {
                        data.state = "error".into();
                        data.text = format!("检查失败：{}", first_line(&error.to_string()));
                    }
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
        self.update_snapshot()
    }

    pub fn download_update(&self) -> Value {
        let download = {
            let data = self.update.lock().expect("update lock");
            (matches!(data.state.as_str(), "available" | "download-error")
                && !data.download_url.is_empty()
                && !data.sha256.is_empty())
            .then(|| (data.download_url.clone(), data.sha256.clone()))
        };
        let Some((url, sha)) = download else {
            return self.update_snapshot();
        };
        if self
            .update_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return self.update_snapshot();
        }
        {
            let mut data = self.update.lock().expect("update lock");
            data.state = "downloading".into();
            data.text = "正在下载…".into();
            data.progress = -1;
        }
        let shared = Arc::clone(&self.update);
        let busy = Arc::clone(&self.update_busy);
        let dest = self.root.join("update");
        thread::spawn(move || {
            let progress = Arc::clone(&shared);
            let result = updater::download(
                &url,
                &dest,
                &sha,
                move |_total, percent| {
                    if let Ok(mut data) = progress.lock() {
                        data.progress = i64::from(percent);
                    }
                },
                Duration::from_secs(30),
                false,
            );
            if let Ok(mut data) = shared.lock() {
                match result {
                    Ok(path) => {
                        data.file = path.to_string_lossy().into_owned();
                        data.state = "downloaded".into();
                        data.progress = 100;
                        data.text = format!("v{} 已下载并验证", data.latest);
                    }
                    Err(error) => {
                        data.state = "download-error".into();
                        data.text = format!("下载失败：{}", first_line(&error.to_string()));
                    }
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
        self.update_snapshot()
    }

    pub fn install_update(&self) -> Value {
        let client = self.update_client.clone();
        self.install_with(move |app, archive, sha256, root| {
            let client_pid = client.and_then(|client| match sys::process_identity(client.pid) {
                Err(_) => None,
                Ok(Some(current)) if current != client => None,
                _ => Some(client.pid),
            });
            updater::launch_service_install(app, archive, sha256, root, client_pid)
        })
    }

    fn install_with(
        &self,
        launch: impl FnOnce(
            &Path,
            &Path,
            &str,
            &Path,
        ) -> Result<updater::InstallLaunch, updater::UpdateError>
        + Send
        + 'static,
    ) -> Value {
        {
            let mut data = self.update.lock().expect("update lock");
            if data.state != "downloaded"
                || data.file.is_empty()
                || data.sha256.is_empty()
                || self
                    .update_busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                drop(data);
                return self.update_snapshot();
            }
            data.state = "installing".into();
            data.text = "正在准备安装更新…".into();
        }
        let (archive, hash) = {
            let data = self.update.lock().expect("update lock");
            (PathBuf::from(&data.file), data.sha256.clone())
        };
        let app = self
            .service_exe
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_owned();
        let root = self.root.clone();
        let shared = Arc::clone(&self.update);
        let busy = Arc::clone(&self.update_busy);
        if let Err(error) = thread::Builder::new()
            .name("aeloc-update-install".into())
            .spawn(move || {
                let result = launch(&app, &archive, &hash, &root);
                let mut data = shared.lock().expect("update lock");
                match result {
                    Ok(installation) => {
                        data.text = if installation.in_place {
                            "更新已准备好，关闭后自动安装".into()
                        } else {
                            format!(
                                "更新已准备好，将安装至 {}",
                                installation.target_dir.display()
                            )
                        };
                        data.exit_ready = true;
                    }
                    Err(error) => {
                        data.state = "downloaded".into();
                        data.text = format!("准备更新失败：{}", first_line(&error.to_string()));
                        busy.store(false, Ordering::SeqCst);
                    }
                }
            })
        {
            let mut data = self.update.lock().expect("update lock");
            data.state = "downloaded".into();
            data.text = format!("无法启动更新任务：{error}");
            self.update_busy.store(false, Ordering::SeqCst);
            drop(data);
            return self.update_snapshot();
        }
        self.update_snapshot()
    }

    pub fn update_folder(&self) -> PathBuf {
        let folder = {
            let data = self.update.lock().expect("update lock");
            Path::new(&data.file).parent().map(Path::to_path_buf)
        };
        folder.unwrap_or_else(|| self.root.join("update"))
    }

    pub fn open_update_folder(&self) {
        open_folder(&self.update_folder());
    }

    pub fn open_data_dir(&self) {
        open_folder(&self.root);
    }

    pub fn data_usage(&self) -> String {
        let mut total = 0_u64;
        let mut files = 0_u64;
        if walk_usage(&self.root, &mut total, &mut files).is_err() {
            return "—".into();
        }
        format!("{} · {} 个文件", human_size(total), files)
    }

    pub fn clear_ai_cache(&self) -> Value {
        let path = self.root.join("ai-cache.json");
        let result = match fs::remove_file(&path) {
            Ok(()) => Ok("已清空 AI 翻译缓存（下次翻译会重新请求）".to_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok("翻译缓存已经是空的".to_owned())
            }
            Err(error) => Err(format!("清理失败：{error}")),
        };
        let mut value = self.snapshot();
        match result {
            Ok(message) => value["message"] = json!(message),
            Err(message) => {
                value["message"] = json!(message);
                value["failed"] = json!(true);
            }
        }
        value
    }
}

fn cache_entries(root: &Path) -> usize {
    aelocalizer_translation::Cache::open(root.join("ai-cache.json")).len()
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

fn walk_usage(path: &Path, total: &mut u64, files: &mut u64) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            walk_usage(&entry.path(), total, files)?;
        } else if file_type.is_file() {
            *total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            *files += 1;
        }
    }
    Ok(())
}

fn human_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} GB")
}

fn open_folder(path: &Path) {
    let _ = fs::create_dir_all(path);
    #[cfg(windows)]
    {
        let _ = Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

#[cfg(test)]
mod update_state_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn idle_update_actions_return_without_waiting_for_the_same_lock() {
        let folder = tempfile::tempdir().unwrap();
        let desktop = SettingsUi::new(folder.path());
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let download = desktop.download_update();
            let install = desktop.install_update();
            let _ = send.send((download, install));
        });
        let (download, install) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(download["update"]["state"], "");
        assert_eq!(install["update"]["state"], "");
    }

    #[test]
    fn install_waits_for_the_helper_and_a_failed_launch_can_retry() {
        let folder = tempfile::tempdir().unwrap();
        let desktop = SettingsUi::new(folder.path());
        {
            let mut update = desktop.update.lock().unwrap();
            update.state = "downloaded".into();
            update.file = folder
                .path()
                .join("update.zip")
                .to_string_lossy()
                .into_owned();
            update.sha256 = "ab".repeat(32);
        }
        let (started, startup) = mpsc::channel();
        let (failure, fail_after) = mpsc::channel();
        desktop.install_with(move |_, archive, sha, _| {
            assert_eq!(archive.file_name().unwrap(), "update.zip");
            assert_eq!(sha, "ab".repeat(32));
            started.send(()).unwrap();
            fail_after.recv().unwrap();
            Err(updater::UpdateError::Io(io::Error::other("fixture error")))
        });
        startup.recv_timeout(Duration::from_secs(2)).unwrap();
        let pending = desktop.snapshot();
        assert_eq!(pending["update"]["state"], "installing");
        assert_eq!(pending["update"]["exitReady"], false);
        failure.send(()).unwrap();
        wait_for_update(&desktop, |update| update["state"] == "downloaded");

        desktop.install_with(|app, _, _, root| {
            Ok(updater::InstallLaunch {
                target_dir: app.into(),
                log_path: root.join("test-helper.log"),
                in_place: true,
            })
        });
        let ready = wait_for_update(&desktop, |update| update["exitReady"] == true);
        assert_eq!(ready["state"], "installing");
    }

    fn wait_for_update(desktop: &SettingsUi, completed: impl Fn(&Value) -> bool) -> Value {
        let start = std::time::Instant::now();
        loop {
            let snapshot = desktop.snapshot();
            let update = &snapshot["update"];
            if completed(update) {
                return update.clone();
            }
            assert!(start.elapsed() < Duration::from_secs(2), "{update}");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
