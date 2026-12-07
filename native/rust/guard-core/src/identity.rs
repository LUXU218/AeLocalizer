//! Host identity and tri-state liveness checks.
//!
//! `dead` is only reported for a definitive process exit/PID absence.
//! Access-denied and temporary query failures stay `unknown` so callers never
//! authorize cleanup from an inconclusive probe.

use std::{
    ffi::OsString,
    io,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentity {
    pub pid: u32,
    pub ctime: u64,
    pub image: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostStatus {
    Alive,
    Dead,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("host process is gone")]
pub struct HostGone;

/// A validated AE process. The image path is absolute and normalized the same
/// way as `os.path.normcase(os.path.abspath(image))`.
pub fn process_identity(pid: u32) -> Result<Option<HostIdentity>, HostGone> {
    if pid == 0 {
        return Err(HostGone);
    }
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Err(HostGone);
        }
        return Ok(None);
    }

    let result = unsafe { read_identity(handle, pid) };
    unsafe { CloseHandle(handle) };
    result
}

unsafe fn read_identity(
    handle: *mut std::ffi::c_void,
    pid: u32,
) -> Result<Option<HostIdentity>, HostGone> {
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    if wait == WAIT_OBJECT_0 {
        return Err(HostGone);
    }
    if wait != WAIT_TIMEOUT {
        return Ok(None);
    }

    let mut created = windows_sys::Win32::Foundation::FILETIME::default();
    let mut exited = windows_sys::Win32::Foundation::FILETIME::default();
    let mut kernel = windows_sys::Win32::Foundation::FILETIME::default();
    let mut user = windows_sys::Win32::Foundation::FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Ok(None);
    }
    let ctime = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);

    let mut buffer = vec![0u16; 32768];
    let mut size = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) } == 0 {
        return Ok(None);
    }
    let image = OsString::from_wide(&buffer[..size as usize])
        .to_string_lossy()
        .into_owned();
    Ok(Some(HostIdentity {
        pid,
        ctime,
        image: normalize_image(&image),
    }))
}

/// Python protocol: an integer, or a definite 16-hex string; decimal strings
/// must not be interpreted as hex first. Invalid values map to zero.
pub fn parse_ctime(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) if !text.is_empty() => {
            let text = text.trim();
            if text.len() == 16
                && let Ok(value) = u64::from_str_radix(text, 16)
            {
                return value;
            }
            if text.bytes().all(|byte| byte.is_ascii_digit()) {
                return text.parse().unwrap_or(0);
            }
            u64::from_str_radix(text, 16).unwrap_or(0)
        }
        _ => 0,
    }
}

pub fn normalize_image(image: &str) -> String {
    let path = Path::new(image);
    let absolute = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut text = absolute.to_string_lossy().replace('/', "\\");
    if text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_lowercase()
}

pub fn validate_production_host(value: &Value) -> Option<HostIdentity> {
    let object = value.as_object()?;
    let pid = object.get("pid")?.as_u64()?;
    if pid == 0 || pid > u32::MAX as u64 {
        return None;
    }
    let want_ctime = parse_ctime(object.get("ctime"));
    let image = object.get("image")?.as_str()?;
    if want_ctime == 0 || image.is_empty() {
        return None;
    }
    let actual = process_identity(pid as u32).ok()??;
    if actual.ctime != want_ctime {
        return None;
    }
    let wanted_image = normalize_image(image);
    if !wanted_image.ends_with("afterfx.exe") || actual.image != wanted_image {
        return None;
    }
    Some(actual)
}

/// Shared lock/session identity comparison used by status and replacement
/// checks.
pub fn same_identity(actual: &HostIdentity, expected: &HostIdentity) -> bool {
    actual.ctime == expected.ctime && actual.image.eq_ignore_ascii_case(&expected.image)
}

/// Host validation and liveness. A fake probe used by tests treats any host it
/// cannot validate as dead, matching the Python injected-validator behavior.
pub trait HostProbe: Send + Sync {
    fn validate(&self, value: &Value) -> Option<HostIdentity>;
    fn status(&self, host: &HostIdentity) -> HostStatus;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ProductionProbe;

impl HostProbe for ProductionProbe {
    fn validate(&self, value: &Value) -> Option<HostIdentity> {
        validate_production_host(value)
    }

    fn status(&self, host: &HostIdentity) -> HostStatus {
        match process_identity(host.pid) {
            Err(HostGone) => HostStatus::Dead,
            Ok(None) => HostStatus::Unknown,
            Ok(Some(actual)) if same_identity(&actual, host) => HostStatus::Alive,
            Ok(Some(_)) => HostStatus::Dead,
        }
    }
}
