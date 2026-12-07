//! Frida-backed effect-title hook.
//!
//! This is an independently attachable title session (the Python runtime also
//! owns the title hook separately from the parameter paint hook). It only
//! installs the verified `CTopicPane` getter hook and exposes pause/restore
//! RPCs; it never writes parameter definitions.

use std::{collections::BTreeSet, thread, time::Duration};

use aelocalizer_frida_host::{Host, HostConfig};
use serde_json::{Map, Value, json};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM},
        Graphics::Gdi::{InvalidateRect, RedrawWindow},
        UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId},
        },
    },
    core::BOOL,
};

use crate::{
    Target,
    title::{RestoreReport, TitleBackend, TitleMap, TitleStats},
};

const AGENT: &str = include_str!("title_agent.js");
const RPC_TIMEOUT: Duration = Duration::from_secs(5);

pub struct FridaTitleBackend {
    profile: Value,
    host: Option<Host>,
    target: Option<Target>,
    window: u64,
}

impl FridaTitleBackend {
    pub fn new(profile: Value) -> Self {
        Self {
            profile,
            host: None,
            target: None,
            window: 0,
        }
    }

    pub fn is_attached(&self) -> bool {
        self.host.is_some()
    }

    fn rpc(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        let host = self.host.as_ref().ok_or("title-agent-not-loaded")?;
        host.rpc(method, args, RPC_TIMEOUT)
            .map_err(|error| error.to_string())
    }

    /// Mark the AE main window dirty so the title getter runs on the next
    /// paint. This is asynchronous and never pumps WM_PAINT from this thread.
    pub fn request_redraw(&self, attempts: usize) -> usize {
        redraw_window(self.window, attempts)
    }

    fn release(&mut self) -> bool {
        let Some(host) = self.host.take() else {
            return true;
        };
        let unload = host.unload_script();
        let shutdown = host.shutdown();
        unload.is_ok() && shutdown.is_ok()
    }
}

impl TitleBackend for FridaTitleBackend {
    fn start(
        &mut self,
        target: &Target,
        map: &TitleMap,
        scope: Option<&BTreeSet<String>>,
    ) -> Result<(), String> {
        if self.host.is_some() && self.target.as_ref() == Some(target) {
            return Ok(());
        }
        self.release();
        target.validate()?;
        let window = find_main_window(target.pid)?;
        let source = render_title_agent(&self.profile, map, scope, window)?;
        let host = Host::spawn(HostConfig::default()).map_err(|error| error.to_string())?;
        if let Err(error) = host.wait_ready(Duration::from_secs(15)) {
            let _ = host.shutdown();
            return Err(format!("title-agent-ready:{error}"));
        }
        if let Err(error) = host.attach(target.pid) {
            let _ = host.shutdown();
            return Err(format!("title-agent-attach:{error}"));
        }
        if let Err(error) = host.load_script(source, "aeloc-effect-title") {
            let _ = host.shutdown();
            return Err(format!("title-agent-load:{error}"));
        }
        let ready = host
            .rpc("ready", &[], RPC_TIMEOUT)
            .map_err(|error| error.to_string());
        match ready {
            Ok(Value::Bool(true)) => {}
            Ok(_) => {
                let _ = host.unload_script();
                let _ = host.shutdown();
                return Err("title-agent:layout-not-ready".into());
            }
            Err(error) => {
                let _ = host.unload_script();
                let _ = host.shutdown();
                return Err(format!("title-agent-ready-rpc:{error}"));
            }
        }
        self.host = Some(host);
        self.target = Some(target.clone());
        self.window = window;
        Ok(())
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let value = self.rpc("setpaused", &[json!(!enabled)])?;
        match value {
            Value::Number(_) | Value::Array(_) => Ok(()),
            _ => Err("title-agent:pause-rejected".into()),
        }
    }

    fn restore(&mut self) -> Result<RestoreReport, String> {
        let mut last = RestoreReport::default();
        for _ in 0..20 {
            let value = self.rpc("restoreTitles", &[json!(format!("0x{:X}", self.window))])?;
            let object = value
                .as_object()
                .ok_or_else(|| "title-agent:restore-response".to_owned())?;
            let pending = object.get("pending").and_then(Value::as_u64).unwrap_or(1);
            let panes = object.get("panes").and_then(Value::as_u64).unwrap_or(0) as usize;
            let restored = object
                .get("restored_panes")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            last = RestoreReport {
                pending: pending != 0,
                restored,
                panes,
            };
            if pending == 0 {
                return Ok(last);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(last)
    }

    fn stats(&mut self) -> Result<TitleStats, String> {
        let value = self.rpc("stats", &[])?;
        let object = value
            .as_object()
            .ok_or_else(|| "title-agent:stats-response".to_owned())?;
        let number = |key: &str| object.get(key).and_then(Value::as_u64).unwrap_or(0);
        Ok(TitleStats {
            running: self.host.is_some(),
            paused: object
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            panes: number("panes") as usize,
            patched: number("namePatched"),
            pending: 0,
            wake: None,
            errors: number("nameErrors"),
            error: object
                .get("nameErr")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default(),
        })
    }

    fn close(&mut self) -> bool {
        self.release()
    }
}

pub fn render_title_agent(
    profile: &Value,
    map: &TitleMap,
    scope: Option<&BTreeSet<String>>,
    window: u64,
) -> Result<String, String> {
    let titles =
        serde_json::to_string(&map.translations).map_err(|error| format!("title-map:{error}"))?;
    let titles_json = json_text(&Value::String(titles));
    let registered = serde_json::to_string(&map.title_names)
        .map_err(|error| format!("title-registry:{error}"))?;
    let registered_json = json_text(&Value::String(registered));
    let mut real = Map::new();
    for name in &map.real_names {
        real.insert(name.clone(), json!(1));
    }
    let real_json = json_text(&Value::String(json_text(&Value::Object(real))));
    let scope_value = scope
        .map(|names| json!(names.iter().cloned().collect::<Vec<_>>()))
        .unwrap_or(Value::Null);
    let mut source = AGENT.to_owned();
    for (token, value) in [
        ("MAP_JSON", titles_json),
        ("TITLE_NAMES_JSON", registered_json),
        ("REAL_JSON", real_json),
        ("EFFECT_SCOPE_JSON", json_text(&scope_value)),
        ("TITLE_OWNER_JSON", json_text(profile)),
        (
            "WINDOW_HANDLE_JSON",
            json_text(&Value::String(format!("0x{window:X}"))),
        ),
    ] {
        source = source.replace(token, &value);
    }
    if [
        "MAP_JSON",
        "TITLE_NAMES_JSON",
        "REAL_JSON",
        "TITLE_OWNER_JSON",
    ]
    .iter()
    .any(|token| source.contains(token))
    {
        return Err("title-agent:unreplaced-placeholder".into());
    }
    Ok(source)
}

fn json_text(value: &Value) -> String {
    serde_json::to_string(value).expect("JSON serialization")
}

pub(crate) fn invalidate_window(window: u64) -> bool {
    if window == 0 {
        return false;
    }
    let hwnd = window as HWND;
    let flags = 0x1 | 0x4 | 0x80 | 0x400;
    let redraw = unsafe { RedrawWindow(hwnd, std::ptr::null(), std::ptr::null_mut(), flags) };
    let invalid = unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    redraw != 0 || invalid != 0
}

pub fn request_main_window_redraw(pid: u32) -> bool {
    find_main_window(pid).is_ok_and(invalidate_window)
}

pub(crate) fn redraw_window(window: u64, attempts: usize) -> usize {
    if window == 0 {
        return 0;
    }
    let mut marked = 0;
    for _ in 0..attempts {
        if invalidate_window(window) {
            marked += 1;
        }
        thread::sleep(Duration::from_millis(120));
    }
    marked
}

struct WindowSearch {
    pid: u32,
    found: Vec<u64>,
}

pub(crate) fn find_main_window(pid: u32) -> Result<u64, String> {
    let mut search = WindowSearch {
        pid,
        found: Vec::new(),
    };
    let ok = unsafe {
        EnumWindows(
            Some(enum_window),
            &mut search as *mut WindowSearch as LPARAM,
        )
    };
    if ok == 0 {
        return Err("effect-title:enum-windows-failed".into());
    }
    if search.found.len() != 1 {
        return Err(format!(
            "effect-title:main-window-count:{}",
            search.found.len()
        ));
    }
    let hwnd = search.found[0];
    if unsafe { IsWindowEnabled(hwnd as HWND) } == 0 {
        return Err("effect-title:main-window-disabled".into());
    }
    Ok(hwnd)
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let search = &mut *(lparam as *mut WindowSearch);
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner != search.pid {
            return 1;
        }
        let mut class = [0u16; 256];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        if len <= 0 {
            return 1;
        }
        let class = String::from_utf16_lossy(&class[..len as usize]);
        if class.starts_with("AE_CApplication_") {
            search.found.push(hwnd as usize as u64);
        }
        1
    }
}
