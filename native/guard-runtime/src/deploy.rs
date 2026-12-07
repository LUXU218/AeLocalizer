//! Immutable version directories, manifest verification and atomic activation.
//!
//! Layout under `DATA_ROOT/guard_runtime/rust`:
//!   versions/<version>/manifest.json + aelocalizer-guard-host.exe
//!   current.json    active version + embedded manifest
//!   previous.json   last active version for rollback
//!   .staging-*      deployment-only temporary directories
//!
//! A source path is never stored or used after installation. Runtime launch
//! always uses the verified path under the data root.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sys::{self, PROTOCOL, RuntimePaths};

pub const SCHEMA: u32 = 1;
pub const RUNTIME: &str = "rust-guard";
pub const HOST_BINARY: &str = "aelocalizer-guard-host.exe";
pub const MANIFEST_FILE: &str = "manifest.json";
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const RENAME_ATTEMPTS: usize = 40;
const RENAME_DELAY: Duration = Duration::from_millis(20);
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub runtime: String,
    pub protocol: String,
    pub version: String,
    pub binary: String,
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentPointer {
    pub schema: u32,
    pub runtime: String,
    pub protocol: String,
    pub version: String,
    pub manifest_sha256: String,
    pub manifest: Manifest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deployment {
    root: PathBuf,
    manifest: Manifest,
}

impl Deployment {
    pub fn version(&self) -> &str {
        &self.manifest.version
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn binary_path(&self) -> PathBuf {
        self.root.join(&self.manifest.binary)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub deployment: Deployment,
    pub already_installed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("运行时部署 I/O 失败：{0}")]
    Io(#[from] io::Error),
    #[error("运行时 manifest 无效：{0}")]
    Manifest(String),
    #[error("运行时版本号不安全：{0}")]
    UnsafeVersion(String),
    #[error("运行时源文件不安全：{0}")]
    UnsafeFile(String),
    #[error("运行时源目录为空")]
    EmptySource,
    #[error("源目录缺少可部署的 guard-host 二进制")]
    MissingBinary,
    #[error("运行时版本冲突：{0}")]
    VersionConflict(String),
    #[error("运行时版本尚未部署：{0}")]
    NotInstalled(String),
    #[error("运行时文件 SHA-256 不匹配：{file}")]
    HashMismatch { file: String },
    #[error("运行时正在使用中，拒绝部署或升级")]
    Running,
    #[error("当前没有可回滚的上一版本")]
    NoPrevious,
}

pub struct RuntimeStore {
    paths: RuntimePaths,
    root: PathBuf,
}

impl RuntimeStore {
    pub fn new(paths: RuntimePaths) -> Self {
        let root = paths.rust_dir.clone();
        Self { paths, root }
    }

    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub fn present(&self) -> bool {
        self.root.join("current.json").is_file()
    }

    pub fn current_version(&self) -> Option<String> {
        self.read_pointer(&self.root.join("current.json"))
            .ok()
            .flatten()
            .map(|pointer| pointer.version)
    }

    pub fn current(&self) -> Result<Option<Deployment>, DeployError> {
        self.load_pointer(&self.root.join("current.json"))
    }

    pub fn previous(&self) -> Result<Option<Deployment>, DeployError> {
        self.load_pointer(&self.root.join("previous.json"))
    }

    pub fn install_from_dir(&self, source: &Path, version: &str) -> Result<Installed, DeployError> {
        validate_version(version)?;
        if sys::runtime_in_use(&self.paths) {
            return Err(DeployError::Running);
        }
        let files = source_files(source)?;
        self.install_files(version, files)
    }

    pub fn install_binary(&self, source: &Path, version: &str) -> Result<Installed, DeployError> {
        validate_version(version)?;
        if sys::runtime_in_use(&self.paths) {
            return Err(DeployError::Running);
        }
        if !source.is_file() {
            return Err(DeployError::MissingBinary);
        }
        self.install_files(
            version,
            vec![(HOST_BINARY.to_owned(), source.to_path_buf())],
        )
    }

    pub fn activate(&self, version: &str) -> Result<Deployment, DeployError> {
        validate_version(version)?;
        let deployment = self.load_deployment(version)?;
        if self
            .current()?
            .as_ref()
            .is_some_and(|current| current.version() == deployment.version())
        {
            return Ok(deployment);
        }
        if sys::runtime_in_use(&self.paths) {
            return Err(DeployError::Running);
        }
        let current = self.current()?;
        if let Some(current) = &current {
            self.write_pointer(&self.root.join("previous.json"), current)?;
        }
        self.write_pointer(&self.root.join("current.json"), &deployment)?;
        Ok(deployment)
    }

    pub fn rollback(&self) -> Result<Deployment, DeployError> {
        if sys::runtime_in_use(&self.paths) {
            return Err(DeployError::Running);
        }
        let Some(current) = self.current()? else {
            return Err(DeployError::NoPrevious);
        };
        let Some(previous) = self.previous()? else {
            return Err(DeployError::NoPrevious);
        };
        self.write_pointer(&self.root.join("current.json"), &previous)?;
        self.write_pointer(&self.root.join("previous.json"), &current)?;
        Ok(previous)
    }

    pub fn verify(&self, deployment: &Deployment) -> Result<(), DeployError> {
        verify_manifest(&deployment.root, &deployment.manifest)
    }

    fn install_files(
        &self,
        version: &str,
        files: Vec<(String, PathBuf)>,
    ) -> Result<Installed, DeployError> {
        if files.is_empty() {
            return Err(DeployError::EmptySource);
        }
        fs::create_dir_all(self.root.join("versions"))?;
        let target = self.root.join("versions").join(version);
        if target.exists() {
            let existing = self.load_deployment(version)?;
            let candidate = build_manifest(version, &files)?;
            if candidate == existing.manifest {
                return Ok(Installed {
                    deployment: existing,
                    already_installed: true,
                });
            }
            return Err(DeployError::VersionConflict(version.to_owned()));
        }

        let staging = self
            .root
            .join(format!(".staging-{}-{}", process::id(), unique_sequence()));
        let mut guard = StagingGuard {
            path: staging.clone(),
            committed: false,
        };
        fs::create_dir_all(&staging)?;
        let mut hashes = BTreeMap::new();
        for (name, source) in &files {
            validate_file_name(name)?;
            let meta = fs::metadata(source)?;
            if !meta.is_file() {
                return Err(DeployError::UnsafeFile(
                    source.to_string_lossy().into_owned(),
                ));
            }
            if meta.len() > MAX_FILE_BYTES {
                return Err(DeployError::UnsafeFile(format!("{name} 过大")));
            }
            let destination = staging.join(name);
            copy_file(source, &destination)?;
            hashes.insert(name.clone(), sha256_file(&destination)?);
        }
        let binary = files
            .iter()
            .map(|(name, _)| name)
            .find(|name| name.as_str() == HOST_BINARY)
            .or_else(|| {
                let executables: Vec<_> = files
                    .iter()
                    .map(|(name, _)| name)
                    .filter(|name| name.to_ascii_lowercase().ends_with(".exe"))
                    .collect();
                (executables.len() == 1).then(|| executables[0])
            })
            .cloned()
            .ok_or(DeployError::MissingBinary)?;
        let manifest = Manifest {
            schema: SCHEMA,
            runtime: RUNTIME.to_owned(),
            protocol: PROTOCOL.to_owned(),
            version: version.to_owned(),
            binary,
            files: hashes,
        };
        write_json_atomic(&staging.join(MANIFEST_FILE), &manifest)?;
        verify_manifest(&staging, &manifest)?;
        fs::rename(&staging, &target)?;
        guard.committed = true;
        let deployment = Deployment {
            root: target,
            manifest,
        };
        Ok(Installed {
            deployment,
            already_installed: false,
        })
    }

    fn load_deployment(&self, version: &str) -> Result<Deployment, DeployError> {
        validate_version(version)?;
        let root = self.root.join("versions").join(version);
        let raw = fs::read(root.join(MANIFEST_FILE))
            .map_err(|_| DeployError::NotInstalled(version.to_owned()))?;
        let manifest: Manifest = serde_json::from_slice(&raw)
            .map_err(|error| DeployError::Manifest(error.to_string()))?;
        if manifest.version != version
            || manifest.schema != SCHEMA
            || manifest.runtime != RUNTIME
            || manifest.protocol != PROTOCOL
        {
            return Err(DeployError::Manifest(
                "manifest 与版本目录不匹配".to_owned(),
            ));
        }
        verify_manifest(&root, &manifest)?;
        Ok(Deployment { root, manifest })
    }

    fn load_pointer(&self, path: &Path) -> Result<Option<Deployment>, DeployError> {
        let Some(pointer) = self.read_pointer(path)? else {
            return Ok(None);
        };
        let deployment = self.load_deployment(&pointer.version)?;
        if deployment.manifest != pointer.manifest {
            return Err(DeployError::Manifest(
                "current/previous 与版本 manifest 不一致".to_owned(),
            ));
        }
        let raw = fs::read(deployment.root.join(MANIFEST_FILE))?;
        if sha256_bytes(&raw) != pointer.manifest_sha256 {
            return Err(DeployError::Manifest(
                "current/previous manifest SHA-256 不一致".to_owned(),
            ));
        }
        Ok(Some(deployment))
    }

    fn read_pointer(&self, path: &Path) -> Result<Option<CurrentPointer>, DeployError> {
        match fs::read(path) {
            Ok(raw) => {
                let pointer: CurrentPointer = serde_json::from_slice(&raw)
                    .map_err(|error| DeployError::Manifest(error.to_string()))?;
                if pointer.schema != SCHEMA
                    || pointer.runtime != RUNTIME
                    || pointer.protocol != PROTOCOL
                {
                    return Err(DeployError::Manifest(
                        "current/previous 协议不匹配".to_owned(),
                    ));
                }
                validate_version(&pointer.version)?;
                Ok(Some(pointer))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DeployError::Io(error)),
        }
    }

    fn write_pointer(&self, path: &Path, deployment: &Deployment) -> Result<(), DeployError> {
        let raw = fs::read(deployment.root.join(MANIFEST_FILE))?;
        let pointer = CurrentPointer {
            schema: SCHEMA,
            runtime: RUNTIME.to_owned(),
            protocol: PROTOCOL.to_owned(),
            version: deployment.manifest.version.clone(),
            manifest_sha256: sha256_bytes(&raw),
            manifest: deployment.manifest.clone(),
        };
        write_json_atomic(path, &pointer)?;
        Ok(())
    }
}

struct StagingGuard {
    path: PathBuf,
    committed: bool,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn source_files(source: &Path) -> Result<Vec<(String, PathBuf)>, DeployError> {
    if !source.is_dir() {
        return Err(DeployError::EmptySource);
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == MANIFEST_FILE {
            continue;
        }
        let ty = entry.file_type()?;
        if !ty.is_file() {
            return Err(DeployError::UnsafeFile(name));
        }
        validate_file_name(&name)?;
        files.push((name, entry.path()));
    }
    if files.is_empty() {
        return Err(DeployError::EmptySource);
    }
    Ok(files)
}

fn build_manifest(version: &str, files: &[(String, PathBuf)]) -> Result<Manifest, DeployError> {
    let mut hashes = BTreeMap::new();
    for (name, source) in files {
        validate_file_name(name)?;
        hashes.insert(name.clone(), sha256_file(source)?);
    }
    let binary = files
        .iter()
        .map(|(name, _)| name)
        .find(|name| name.as_str() == HOST_BINARY)
        .or_else(|| {
            let executables: Vec<_> = files
                .iter()
                .map(|(name, _)| name)
                .filter(|name| name.to_ascii_lowercase().ends_with(".exe"))
                .collect();
            (executables.len() == 1).then(|| executables[0])
        })
        .cloned()
        .ok_or(DeployError::MissingBinary)?;
    Ok(Manifest {
        schema: SCHEMA,
        runtime: RUNTIME.to_owned(),
        protocol: PROTOCOL.to_owned(),
        version: version.to_owned(),
        binary,
        files: hashes,
    })
}

fn verify_manifest(root: &Path, manifest: &Manifest) -> Result<(), DeployError> {
    if manifest.schema != SCHEMA
        || manifest.runtime != RUNTIME
        || manifest.protocol != PROTOCOL
        || manifest.binary.is_empty()
        || !manifest.files.contains_key(&manifest.binary)
    {
        return Err(DeployError::Manifest("manifest 字段无效".to_owned()));
    }
    for (name, expected) in &manifest.files {
        validate_file_name(name)?;
        let path = root.join(name);
        let actual =
            sha256_file(&path).map_err(|_| DeployError::HashMismatch { file: name.clone() })?;
        if &actual != expected {
            return Err(DeployError::HashMismatch { file: name.clone() });
        }
    }
    Ok(())
}

pub fn validate_version(version: &str) -> Result<(), DeployError> {
    if version.is_empty()
        || version.len() > 64
        || version == "."
        || version == ".."
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+'))
    {
        return Err(DeployError::UnsafeVersion(version.to_owned()));
    }
    Ok(())
}

fn validate_file_name(name: &str) -> Result<(), DeployError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || Path::new(name).file_name().is_none()
    {
        return Err(DeployError::UnsafeFile(name.to_owned()));
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> io::Result<()> {
    let mut input = File::open(source)?;
    let mut output = File::create(destination)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(())
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1 << 20];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), DeployError> {
    let directory = path
        .parent()
        .ok_or_else(|| DeployError::Manifest("目标路径无父目录".to_owned()))?;
    fs::create_dir_all(directory)?;
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| DeployError::Manifest(error.to_string()))?;
    let temporary = directory.join(format!(
        "{}.tmp.{}.{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("deploy"),
        process::id(),
        unique_sequence()
    ));
    let result = (|| -> io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(&bytes)?;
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
            "manifest 替换重试次数耗尽",
        ))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(DeployError::Io)
}

fn unique_sequence() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    nanos ^ TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{self, RuntimePaths};
    use std::fs;
    use tempfile::tempdir;

    fn source(folder: &Path, content: &[u8]) -> PathBuf {
        let source = folder.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join(HOST_BINARY), content).unwrap();
        source
    }

    fn store(folder: &Path) -> RuntimeStore {
        let paths = RuntimePaths::new(folder.join("data"), None);
        paths.ensure().unwrap();
        RuntimeStore::new(paths)
    }

    #[test]
    fn install_activate_and_verify_use_data_root_only() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        let installed = store.install_from_dir(&source, "1.0.0").unwrap();
        assert!(!installed.already_installed);
        assert!(
            installed
                .deployment
                .binary_path()
                .starts_with(&store.paths.data_root)
        );
        let current = store.activate("1.0.0").unwrap();
        assert_eq!(current.version(), "1.0.0");
        assert_eq!(store.current().unwrap().unwrap().version(), "1.0.0");
        assert!(store.verify(&current).is_ok());
        let leftovers: Vec<_> = fs::read_dir(&store.root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".staging-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn repeated_install_is_idempotent_but_changed_bytes_conflict() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        store.install_from_dir(&source, "1.0.0").unwrap();
        let again = store.install_from_dir(&source, "1.0.0").unwrap();
        assert!(again.already_installed);
        fs::write(source.join(HOST_BINARY), b"host-v1-changed").unwrap();
        assert!(matches!(
            store.install_from_dir(&source, "1.0.0"),
            Err(DeployError::VersionConflict(_))
        ));
    }

    #[test]
    fn tampered_binary_is_rejected_by_current_verification() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        let installed = store.install_from_dir(&source, "1.0.0").unwrap();
        store.activate("1.0.0").unwrap();
        fs::write(installed.deployment.binary_path(), b"tampered").unwrap();
        assert!(matches!(
            store.current(),
            Err(DeployError::HashMismatch { .. })
        ));
    }

    #[test]
    fn upgrade_activation_and_rollback_restore_previous_version() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        store.install_from_dir(&source, "1.0.0").unwrap();
        store.activate("1.0.0").unwrap();
        fs::write(source.join(HOST_BINARY), b"host-v2").unwrap();
        store.install_from_dir(&source, "2.0.0").unwrap();
        store.activate("2.0.0").unwrap();
        assert_eq!(store.current().unwrap().unwrap().version(), "2.0.0");
        let rolled = store.rollback().unwrap();
        assert_eq!(rolled.version(), "1.0.0");
        assert_eq!(store.current().unwrap().unwrap().version(), "1.0.0");
        assert_eq!(store.previous().unwrap().unwrap().version(), "2.0.0");
    }

    #[test]
    fn running_guard_rejects_install_and_activation() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        store.install_from_dir(&source, "1.0.0").unwrap();
        store.activate("1.0.0").unwrap();
        let own = sys::process_identity(std::process::id()).unwrap().unwrap();
        fs::write(&store.paths.lock, own.pid.to_string()).unwrap();
        fs::write(
            &store.paths.lock_id,
            serde_json::to_vec(&serde_json::json!({
                "protocol": PROTOCOL,
                "pid": own.pid,
                "ctime": own.ctime,
                "image": own.image,
                "token": "test-token",
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(source.join(HOST_BINARY), b"host-v2").unwrap();
        assert!(matches!(
            store.install_from_dir(&source, "2.0.0"),
            Err(DeployError::Running)
        ));
        assert!(matches!(store.rollback(), Err(DeployError::Running)));
    }

    #[test]
    fn failed_upgrade_keeps_the_active_version() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        store.install_from_dir(&source, "1.0.0").unwrap();
        store.activate("1.0.0").unwrap();

        let broken = folder.path().join("broken");
        fs::create_dir_all(broken.join("nested")).unwrap();
        fs::write(broken.join(HOST_BINARY), b"host-v2").unwrap();
        assert!(matches!(
            store.install_from_dir(&broken, "2.0.0"),
            Err(DeployError::UnsafeFile(_))
        ));
        assert_eq!(store.current().unwrap().unwrap().version(), "1.0.0");
        assert!(!store.root.join("versions/2.0.0").exists());

        fs::write(source.join(HOST_BINARY), b"host-v1-changed").unwrap();
        assert!(matches!(
            store.install_from_dir(&source, "1.0.0"),
            Err(DeployError::VersionConflict(_))
        ));
        assert_eq!(store.current().unwrap().unwrap().version(), "1.0.0");
        let leftovers: Vec<_> = fs::read_dir(&store.root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".staging-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn corrupt_pointer_is_reported_not_used() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let source = source(folder.path(), b"host-v1");
        store.install_from_dir(&source, "1.0.0").unwrap();
        store.activate("1.0.0").unwrap();
        fs::write(store.root.join("current.json"), b"{ broken").unwrap();
        assert!(matches!(store.current(), Err(DeployError::Manifest(_))));
    }

    #[test]
    fn empty_or_unsafe_source_cleans_staging() {
        let folder = tempdir().unwrap();
        let store = store(folder.path());
        let empty = folder.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(matches!(
            store.install_from_dir(&empty, "1.0.0"),
            Err(DeployError::EmptySource)
        ));
        let unsafe_version = source(folder.path(), b"host");
        assert!(matches!(
            store.install_from_dir(&unsafe_version, "../escape"),
            Err(DeployError::UnsafeVersion(_))
        ));
        assert!(!store.root.join("versions/../escape").exists());
    }
}
