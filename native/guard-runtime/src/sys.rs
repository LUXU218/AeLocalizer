//! Windows process identity and control-file liveness used by deployment and
//! lifecycle management. The tri-state rule is intentionally conservative:
//! access denied or an unreadable sidecar is `Unknown`, never "dead".

use std::{
    ffi::OsString,
    fs, io,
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

pub const PROTOCOL: &str = "aeloc-managed-guard/1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentity {
    pub pid: u32,
    pub ctime: u64,
    pub image: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostGone;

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

pub fn normalize_image(image: &str) -> String {
    let path = Path::new(image);
    let absolute = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut text = absolute.to_string_lossy().replace('/', "\\");
    if text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_lowercase()
}

pub fn same_identity(actual: &HostIdentity, expected: &HostIdentity) -> bool {
    actual.ctime == expected.ctime && actual.image.eq_ignore_ascii_case(&expected.image)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockRecord {
    pub pid: u32,
    pub ctime: u64,
    pub image: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockState {
    Alive(LockRecord),
    Dead,
    Unknown,
    Missing,
}

impl LockState {
    pub fn in_use(&self) -> bool {
        matches!(self, Self::Alive(_) | Self::Unknown)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusSnapshot {
    pub protocol: String,
    pub runtime_pid: u32,
    pub runtime_ctime: u64,
    pub control_ready: bool,
    pub ready: bool,
    pub language_ready: bool,
    pub mode: String,
    pub state: String,
    pub phase: String,
    pub error: String,
    pub updated: f64,
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub data_root: PathBuf,
    pub runtime_dir: PathBuf,
    pub rust_dir: PathBuf,
    pub out: PathBuf,
    pub control: PathBuf,
    pub tmp: PathBuf,
    pub engine_dict: PathBuf,
    pub stop_flag: PathBuf,
    pub log: PathBuf,
    pub lock: PathBuf,
    pub lock_id: PathBuf,
    pub start_lock: PathBuf,
    pub request: PathBuf,
    pub status: PathBuf,
    pub dump_now: PathBuf,
}

impl RuntimePaths {
    pub fn new(data_root: impl Into<PathBuf>, engine_dict: Option<PathBuf>) -> Self {
        let data_root = data_root.into();
        let runtime_dir = data_root.join("guard_runtime");
        let out = runtime_dir.join("out");
        let control = runtime_dir.join("control");
        let tmp = runtime_dir.join("tmp");
        let rust_dir = runtime_dir.join("rust");
        let engine_dict = engine_dict.unwrap_or_else(|| data_root.join("engine_dict"));
        let log = out.join("rust-guard.log");
        let lock = out.join("guard.lock");
        let lock_id = out.join("guard.lock.json");
        let start_lock = out.join("rust-start.json");
        let request = control.join("request.json");
        let status = control.join("status.json");
        let dump_now = out.join("DUMP_NOW.flag");
        Self {
            data_root,
            runtime_dir,
            rust_dir,
            out,
            control,
            tmp,
            stop_flag: engine_dict.join("STOP_NOW.flag"),
            log,
            lock,
            lock_id,
            start_lock,
            request,
            status,
            dump_now,
            engine_dict,
        }
    }

    pub fn ensure(&self) -> io::Result<()> {
        fs::create_dir_all(&self.out)?;
        fs::create_dir_all(&self.control)?;
        fs::create_dir_all(&self.tmp)?;
        fs::create_dir_all(&self.rust_dir)
    }
}

pub fn read_status(paths: &RuntimePaths) -> Option<StatusSnapshot> {
    let raw = fs::read(&paths.status).ok()?;
    if raw.len() > (1 << 20) {
        return None;
    }
    let value: Value = serde_json::from_slice(&raw).ok()?;
    let protocol = value.get("protocol")?.as_str()?.to_owned();
    if protocol != PROTOCOL {
        return None;
    }
    Some(StatusSnapshot {
        protocol,
        runtime_pid: value.get("runtime_pid")?.as_u64()? as u32,
        runtime_ctime: value.get("runtime_ctime")?.as_u64()?,
        control_ready: value
            .get("control_ready")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ready: value.get("ready").and_then(Value::as_bool).unwrap_or(false),
        language_ready: value
            .get("language_ready")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        mode: value
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        state: value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        phase: value
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        updated: value.get("updated").and_then(Value::as_f64).unwrap_or(0.0),
        raw: value,
    })
}

pub fn inspect_lock(paths: &RuntimePaths) -> LockState {
    let lock_text = match fs::read_to_string(&paths.lock) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return status_liveness(paths, LockState::Missing);
        }
        Err(_) => return LockState::Unknown,
    };
    let Ok(pid) = lock_text.trim().parse::<u32>() else {
        return LockState::Unknown;
    };
    if pid == 0 {
        return LockState::Unknown;
    }
    let side = fs::read(&paths.lock_id)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    let side_record = side.as_ref().and_then(parse_sidecar);
    let actual = process_identity(pid);
    match actual {
        Err(HostGone) => LockState::Dead,
        Ok(None) => LockState::Unknown,
        Ok(Some(actual)) => {
            let Some(record) = side_record else {
                return LockState::Unknown;
            };
            if record.pid != pid
                || record.ctime != actual.ctime
                || !record.image.eq_ignore_ascii_case(&actual.image)
            {
                return LockState::Dead;
            }
            if record.token.is_empty() {
                return LockState::Unknown;
            }
            LockState::Alive(record)
        }
    }
}

fn status_liveness(paths: &RuntimePaths, fallback: LockState) -> LockState {
    let Some(status) = read_status(paths) else {
        return fallback;
    };
    if status.runtime_pid == 0 || status.runtime_ctime == 0 {
        return fallback;
    }
    match process_identity(status.runtime_pid) {
        Err(HostGone) => LockState::Dead,
        Ok(None) => LockState::Unknown,
        Ok(Some(actual)) if actual.ctime == status.runtime_ctime => LockState::Unknown,
        Ok(Some(_)) => LockState::Dead,
    }
}

fn parse_sidecar(value: &Value) -> Option<LockRecord> {
    if value.get("protocol")?.as_str()? != PROTOCOL {
        return None;
    }
    Some(LockRecord {
        pid: value.get("pid")?.as_u64()? as u32,
        ctime: value.get("ctime")?.as_u64()?,
        image: value.get("image")?.as_str()?.to_owned(),
        token: value.get("token")?.as_str()?.to_owned(),
    })
}

/// A short-lived reservation written by the lifecycle immediately after spawn.
/// It closes the gap before guard-host publishes its own lock/status and keeps
/// a timed-out start from allowing a second host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartRecord {
    pub pid: u32,
    pub ctime: u64,
}

pub fn read_start_record(paths: &RuntimePaths) -> Option<StartRecord> {
    let raw = fs::read(&paths.start_lock).ok()?;
    let value: Value = serde_json::from_slice(&raw).ok()?;
    Some(StartRecord {
        pid: value.get("pid")?.as_u64()? as u32,
        ctime: value.get("ctime")?.as_u64()?,
    })
}

fn start_record_status(record: &StartRecord) -> bool {
    match process_identity(record.pid) {
        Err(HostGone) => false,
        Ok(None) => true,
        Ok(Some(actual)) => actual.ctime == record.ctime,
    }
}

pub fn start_lock_in_use(paths: &RuntimePaths) -> bool {
    read_start_record(paths).is_some_and(|record| start_record_status(&record))
}

pub fn write_start_record(paths: &RuntimePaths, identity: &HostIdentity) -> io::Result<()> {
    fs::create_dir_all(&paths.out)?;
    let temporary = paths
        .start_lock
        .with_extension(format!("tmp.{}", std::process::id()));
    fs::write(
        &temporary,
        serde_json::to_vec(&serde_json::json!({
            "pid": identity.pid,
            "ctime": identity.ctime,
        }))
        .map_err(io::Error::other)?,
    )?;
    match fs::rename(&temporary, &paths.start_lock) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

pub fn clear_start_record(paths: &RuntimePaths) {
    let _ = remove_if_exists(&paths.start_lock);
}

/// True when a guard may still own the data root. Unknown is treated as in-use.
pub fn runtime_in_use(paths: &RuntimePaths) -> bool {
    if start_lock_in_use(paths) {
        return true;
    }
    let lock = inspect_lock(paths);
    if lock.in_use() {
        return true;
    }
    read_status(paths).is_some_and(|status| {
        if status.runtime_pid == 0 || status.runtime_ctime == 0 {
            return false;
        }
        match process_identity(status.runtime_pid) {
            Err(HostGone) => false,
            Ok(None) => true,
            Ok(Some(actual)) => actual.ctime == status.runtime_ctime,
        }
    })
}

/// Remove stale control state only after the identity is definitively dead.
/// Unknown state is never cleaned.
pub fn cleanup_stale(paths: &RuntimePaths) -> Result<bool, io::Error> {
    cleanup_stale_inner(paths, false)
}

pub(crate) fn prepare_start(paths: &RuntimePaths, keep_recovery: bool) -> Result<bool, io::Error> {
    cleanup_stale_inner(paths, keep_recovery)
}

fn cleanup_stale_inner(paths: &RuntimePaths, keep_recovery: bool) -> Result<bool, io::Error> {
    if runtime_in_use(paths) {
        return Ok(false);
    }
    remove_if_exists(&paths.lock)?;
    remove_if_exists(&paths.lock_id)?;
    remove_if_exists(&paths.start_lock)?;
    remove_if_exists(&paths.request)?;
    // The portable Guard reads its last native recovery owner before publishing
    // ready for the new process. Stop/ownership checks still require a live PID.
    if !keep_recovery {
        remove_if_exists(&paths.status)?;
    }
    remove_if_exists(&paths.stop_flag)?;
    remove_if_exists(&paths.dump_now)?;
    for directory in [&paths.out, &paths.control, &paths.tmp] {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.contains(".tmp.") || name.starts_with(".staging-") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(true)
}

pub fn write_stop_flag(paths: &RuntimePaths) -> io::Result<()> {
    fs::create_dir_all(&paths.engine_dict)?;
    fs::write(&paths.stop_flag, b"1")
}

pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn file_tail(path: &Path, limit: usize) -> String {
    let Ok(raw) = fs::read(path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut tail: Vec<&str> = text.lines().rev().take(limit).collect();
    tail.reverse();
    tail.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn own() -> HostIdentity {
        process_identity(std::process::id()).unwrap().unwrap()
    }

    #[test]
    fn portable_restart_keeps_the_previous_native_recovery_receipt() {
        let folder = tempdir().unwrap();
        let paths = RuntimePaths::new(folder.path(), None);
        paths.ensure().unwrap();
        let stale = br#"{"native_recovery_host":{"pid":42,"ctime":5,"image":"AfterFX.exe"}}"#;
        fs::write(&paths.status, stale).unwrap();
        fs::write(&paths.request, "stale request").unwrap();
        assert!(prepare_start(&paths, true).unwrap());
        assert_eq!(fs::read(&paths.status).unwrap(), stale);
        assert!(!paths.request.exists());
        assert!(cleanup_stale(&paths).unwrap());
        assert!(!paths.status.exists());
    }

    fn write_lock(paths: &RuntimePaths, identity: &HostIdentity, token: &str) {
        fs::create_dir_all(&paths.out).unwrap();
        fs::write(&paths.lock, identity.pid.to_string()).unwrap();
        let side = serde_json::json!({
            "protocol": PROTOCOL,
            "pid": identity.pid,
            "ctime": identity.ctime,
            "image": identity.image,
            "token": token,
        });
        fs::write(&paths.lock_id, serde_json::to_vec(&side).unwrap()).unwrap();
    }

    #[test]
    fn own_process_lock_is_alive_and_blocks_cleanup() {
        let folder = tempdir().unwrap();
        let paths = RuntimePaths::new(folder.path(), None);
        paths.ensure().unwrap();
        let own = own();
        write_lock(&paths, &own, "token-1");
        assert!(matches!(inspect_lock(&paths), LockState::Alive(_)));
        assert!(runtime_in_use(&paths));
        assert!(!cleanup_stale(&paths).unwrap());
        assert!(paths.lock.exists());
    }

    #[test]
    fn dead_lock_is_cleaned_after_identity_is_dead() {
        let folder = tempdir().unwrap();
        let paths = RuntimePaths::new(folder.path(), None);
        paths.ensure().unwrap();
        fs::write(&paths.lock, u32::MAX.to_string()).unwrap();
        fs::write(
            &paths.lock_id,
            serde_json::to_vec(&serde_json::json!({
                "protocol": PROTOCOL,
                "pid": u32::MAX,
                "ctime": 1,
                "image": "C:\\missing.exe",
                "token": "dead",
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(inspect_lock(&paths), LockState::Dead));
        assert!(cleanup_stale(&paths).unwrap());
        assert!(!paths.lock.exists());
        assert!(!paths.lock_id.exists());
    }

    #[test]
    fn missing_lock_with_dead_status_is_cleaned() {
        let folder = tempdir().unwrap();
        let paths = RuntimePaths::new(folder.path(), None);
        paths.ensure().unwrap();
        fs::write(
            &paths.status,
            serde_json::to_vec(&serde_json::json!({
                "protocol": PROTOCOL,
                "runtime_pid": u32::MAX,
                "runtime_ctime": 1,
                "control_ready": true,
                "updated": 1.0,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(cleanup_stale(&paths).unwrap());
        assert!(!paths.status.exists());
    }

    #[test]
    fn malformed_lock_is_not_removed() {
        let folder = tempdir().unwrap();
        let paths = RuntimePaths::new(folder.path(), None);
        paths.ensure().unwrap();
        fs::write(&paths.lock, b"garbage").unwrap();
        assert!(matches!(inspect_lock(&paths), LockState::Unknown));
        assert!(!cleanup_stale(&paths).unwrap());
    }
}
