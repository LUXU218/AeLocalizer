//! Control-plane files with the same atomic replace and reader-sharing retry
//! policy as the Python managed guard. A failed publish keeps the previous
//! status instead of inventing a fresh ready document.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime},
};

use serde_json::Value;

pub const MAX_CONTROL_BYTES: u64 = 1 << 20;
const RENAME_ATTEMPTS: usize = 40;
const RENAME_DELAY: Duration = Duration::from_millis(20);

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct ControlPaths {
    pub data_root: PathBuf,
    pub runtime_dir: PathBuf,
    pub out: PathBuf,
    pub control: PathBuf,
    pub tmp: PathBuf,
    pub engine_dict: PathBuf,
    pub stop_flag: PathBuf,
    pub log: PathBuf,
    pub lock: PathBuf,
    pub lock_id: PathBuf,
    pub request: PathBuf,
    pub status: PathBuf,
    pub dump_now: PathBuf,
}

impl ControlPaths {
    pub fn new(data_root: impl Into<PathBuf>, engine_dict: Option<PathBuf>) -> Self {
        let data_root = data_root.into();
        let runtime_dir = data_root.join("guard_runtime");
        let out = runtime_dir.join("out");
        let control = runtime_dir.join("control");
        let tmp = runtime_dir.join("tmp");
        let engine_dict = engine_dict.unwrap_or_else(|| data_root.join("engine_dict"));
        Self {
            stop_flag: engine_dict.join("STOP_NOW.flag"),
            log: out.join("managed_guard.log"),
            lock: out.join("guard.lock"),
            lock_id: out.join("guard.lock.json"),
            request: control.join("request.json"),
            status: control.join("status.json"),
            dump_now: out.join("DUMP_NOW.flag"),
            data_root,
            runtime_dir,
            out,
            control,
            tmp,
            engine_dict,
        }
    }

    pub fn ensure_directories(&self) -> io::Result<()> {
        fs::create_dir_all(&self.out)?;
        fs::create_dir_all(&self.control)?;
        fs::create_dir_all(&self.tmp)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ControlIoError {
    #[error("control file I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("control file is too large")]
    Oversized,
    #[error("control JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

/// Read one JSON document. Missing files are `Ok(None)`; malformed or
/// oversized documents are errors so the caller can log and keep the last
/// accepted state.
pub fn read_json(path: &Path) -> Result<Option<Value>, ControlIoError> {
    Ok(read_json_with_modified(path)?.map(|(value, _)| value))
}

/// Read the timestamp from the same open file as the command. A concurrent
/// atomic replacement may already give the path a different generation.
pub(crate) fn read_json_with_modified(
    path: &Path,
) -> Result<Option<(Value, Option<SystemTime>)>, ControlIoError> {
    let mut attempts = 0;
    loop {
        match read_document(path) {
            Err(ControlIoError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(ControlIoError::Io(error))
                if error.kind() == io::ErrorKind::PermissionDenied && attempts < 4 =>
            {
                attempts += 1;
                thread::sleep(Duration::from_millis(20));
            }
            result => return result.map(Some),
        }
    }
}

fn read_document(path: &Path) -> Result<(Value, Option<SystemTime>), ControlIoError> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_CONTROL_BYTES {
        return Err(ControlIoError::Oversized);
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CONTROL_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_CONTROL_BYTES {
        return Err(ControlIoError::Oversized);
    }
    Ok((serde_json::from_slice(&raw)?, meta.modified().ok()))
}

pub fn write_json(path: &Path, value: &Value) -> Result<(), ControlIoError> {
    let bytes = serde_json::to_vec(value)?;
    atomic_write(path, &bytes).map_err(ControlIoError::Io)
}

pub fn write_text(path: &Path, text: &[u8]) -> Result<(), ControlIoError> {
    atomic_write(path, text).map_err(ControlIoError::Io)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(directory) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control path has no parent",
        ));
    };
    fs::create_dir_all(directory)?;
    let temporary = temp_path(path);
    let result = (|| -> io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        for attempt in 0..RENAME_ATTEMPTS {
            match fs::rename(&temporary, path) {
                Ok(()) => return Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists
                    ) && attempt + 1 < RENAME_ATTEMPTS =>
                {
                    thread::sleep(RENAME_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control file replace retry exhausted",
        ))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

fn temp_path(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("control.json");
    path.with_file_name(format!("{name}.tmp.{}.{}", std::process::id(), sequence))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn missing_request_is_none_and_malformed_is_error() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("request.json");
        assert!(read_json(&path).unwrap().is_none());
        fs::write(&path, b"{ broken").unwrap();
        assert!(matches!(read_json(&path), Err(ControlIoError::Json(_))));
    }

    #[test]
    fn write_replaces_and_leaves_no_temp() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("status.json");
        write_json(&path, &json!({"ready": false})).unwrap();
        write_json(&path, &json!({"ready": true, "text": "中文"})).unwrap();
        let value = read_json(&path).unwrap().unwrap();
        assert_eq!(value["ready"], true);
        assert_eq!(value["text"], "中文");
        let leftovers: Vec<_> = fs::read_dir(folder.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn oversized_document_is_rejected_before_parse() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("huge.json");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_CONTROL_BYTES + 1).unwrap();
        assert!(matches!(read_json(&path), Err(ControlIoError::Oversized)));
    }
}
