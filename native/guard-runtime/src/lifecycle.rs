//! Start/stop/restart and crash inspection for the deployed Rust guard.
//!
//! The host remains an independent process. Calls never hold a child as the
//! source of truth; PID + creation time + sidecar token under DATA_ROOT are
//! authoritative, so a timeout cannot cause a second host to be spawned.

use std::{
    fs::OpenOptions,
    io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    deploy::{DeployError, Deployment, RuntimeStore},
    sys::{self, HostGone, LockState, PROTOCOL, RuntimePaths, StatusSnapshot},
};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const READY_POLL: Duration = Duration::from_millis(50);
const HEARTBEAT_STALE_SECONDS: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimePhase {
    Stopped,
    Ready,
    Running,
    Unresponsive,
    Crashed,
    Unknown,
}

impl RuntimePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Unresponsive => "unresponsive",
            Self::Crashed => "crashed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeSnapshot {
    pub phase: RuntimePhase,
    pub pid: Option<u32>,
    pub ctime: Option<u64>,
    pub session: String,
    pub token: String,
    pub control_ready: bool,
    pub language_ready: bool,
    pub mode: String,
    pub state: String,
    pub phase_text: String,
    pub error: String,
    pub updated: f64,
    pub status: Option<StatusSnapshot>,
}

#[derive(Clone, Debug)]
pub struct StartReport {
    pub pid: u32,
    pub ctime: u64,
    pub version: String,
    pub language_ready: bool,
    pub status: StatusSnapshot,
}

#[derive(Clone, Debug)]
pub struct StopReport {
    pub already_stopped: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("运行时部署不可用：{0}")]
    Deploy(#[from] DeployError),
    #[error("运行时 I/O 失败：{0}")]
    Io(#[from] io::Error),
    #[error("Rust guard-host 未部署")]
    NotInstalled,
    #[error("Rust guard-host 已在运行：pid={0}")]
    AlreadyRunning(u32),
    #[error("Rust guard-host 启动失败：{0}")]
    StartupFailed(String),
    #[error("Rust guard-host 启动超时，进程仍在运行：pid={pid}")]
    StartTimeout { pid: u32 },
    #[error("Rust guard-host 停止超时，进程仍在运行：pid={pid}")]
    StopTimeout { pid: u32 },
    #[error("Rust guard-host 状态不明确，拒绝执行破坏性操作")]
    HostUnknown,
}

pub struct GuardRuntime {
    paths: RuntimePaths,
    store: RuntimeStore,
}

impl GuardRuntime {
    pub fn new(data_root: impl Into<PathBuf>, engine_dict: Option<PathBuf>) -> Self {
        let paths = RuntimePaths::new(data_root, engine_dict);
        let store = RuntimeStore::new(paths.clone());
        Self { paths, store }
    }

    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub fn store(&self) -> &RuntimeStore {
        &self.store
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        let lock = sys::inspect_lock(&self.paths);
        let status = sys::read_status(&self.paths);
        let now = unix_seconds();
        match lock {
            LockState::Alive(record) => {
                let matching = status.as_ref().is_some_and(|status| {
                    status.runtime_pid == record.pid && status.runtime_ctime == record.ctime
                });
                let updated = status.as_ref().map_or(0.0, |status| status.updated);
                let stale = updated > 0.0 && now - updated > HEARTBEAT_STALE_SECONDS;
                let (phase, control_ready, language_ready, mode, state, phase_text, error) =
                    match status.as_ref() {
                        Some(status) if matching && status.control_ready && !stale => (
                            if status.mode == "on" {
                                RuntimePhase::Running
                            } else {
                                RuntimePhase::Ready
                            },
                            status.control_ready,
                            status.language_ready,
                            status.mode.clone(),
                            status.state.clone(),
                            status.phase.clone(),
                            status.error.clone(),
                        ),
                        Some(status) if matching => (
                            RuntimePhase::Unresponsive,
                            status.control_ready,
                            status.language_ready,
                            status.mode.clone(),
                            status.state.clone(),
                            status.phase.clone(),
                            status.error.clone(),
                        ),
                        _ => (
                            RuntimePhase::Unresponsive,
                            false,
                            false,
                            String::new(),
                            String::new(),
                            String::new(),
                            "status missing or mismatched".to_owned(),
                        ),
                    };
                RuntimeSnapshot {
                    phase,
                    pid: Some(record.pid),
                    ctime: Some(record.ctime),
                    session: self.store.current_version().unwrap_or_default(),
                    token: record.token,
                    control_ready,
                    language_ready,
                    mode,
                    state,
                    phase_text,
                    error,
                    updated,
                    status,
                }
            }
            LockState::Unknown => RuntimeSnapshot {
                phase: RuntimePhase::Unknown,
                pid: None,
                ctime: None,
                session: self.store.current_version().unwrap_or_default(),
                token: String::new(),
                control_ready: false,
                language_ready: false,
                mode: String::new(),
                state: String::new(),
                phase_text: String::new(),
                error: "lock identity cannot be verified".to_owned(),
                updated: 0.0,
                status,
            },
            LockState::Dead => RuntimeSnapshot {
                phase: RuntimePhase::Crashed,
                pid: status.as_ref().map(|status| status.runtime_pid),
                ctime: status.as_ref().map(|status| status.runtime_ctime),
                session: self.store.current_version().unwrap_or_default(),
                token: String::new(),
                control_ready: false,
                language_ready: false,
                mode: status
                    .as_ref()
                    .map_or_else(String::new, |status| status.mode.clone()),
                state: status
                    .as_ref()
                    .map_or_else(String::new, |status| status.state.clone()),
                phase_text: status
                    .as_ref()
                    .map_or_else(String::new, |status| status.phase.clone()),
                error: "host process exited".to_owned(),
                updated: status.as_ref().map_or(0.0, |status| status.updated),
                status,
            },
            LockState::Missing => {
                let phase = if status.is_some() {
                    RuntimePhase::Crashed
                } else {
                    RuntimePhase::Stopped
                };
                RuntimeSnapshot {
                    phase,
                    pid: status.as_ref().map(|status| status.runtime_pid),
                    ctime: status.as_ref().map(|status| status.runtime_ctime),
                    session: self.store.current_version().unwrap_or_default(),
                    token: String::new(),
                    control_ready: false,
                    language_ready: false,
                    mode: status
                        .as_ref()
                        .map_or_else(String::new, |status| status.mode.clone()),
                    state: status
                        .as_ref()
                        .map_or_else(String::new, |status| status.state.clone()),
                    phase_text: status
                        .as_ref()
                        .map_or_else(String::new, |status| status.phase.clone()),
                    error: if status.is_some() {
                        "status without a live lock".to_owned()
                    } else {
                        String::new()
                    },
                    updated: status.as_ref().map_or(0.0, |status| status.updated),
                    status,
                }
            }
        }
    }

    pub fn start(&self, timeout: Duration) -> Result<StartReport, RuntimeError> {
        let deployment = self.store.current()?.ok_or(RuntimeError::NotInstalled)?;
        self.start_binary(
            &deployment.binary_path(),
            deployment.version(),
            false,
            timeout,
        )
    }

    /// Start the already verified executable from an unpacked portable distribution.
    pub fn start_portable(
        &self,
        binary: &Path,
        version: &str,
        timeout: Duration,
    ) -> Result<StartReport, RuntimeError> {
        self.start_binary(binary, version, true, timeout)
    }

    fn start_binary(
        &self,
        binary: &Path,
        version: &str,
        portable: bool,
        timeout: Duration,
    ) -> Result<StartReport, RuntimeError> {
        if sys::start_lock_in_use(&self.paths)
            && let Some(record) = sys::read_start_record(&self.paths)
        {
            return Err(RuntimeError::AlreadyRunning(record.pid));
        }
        if sys::runtime_in_use(&self.paths) {
            let snapshot = self.snapshot();
            return Err(RuntimeError::AlreadyRunning(snapshot.pid.unwrap_or(0)));
        }
        self.paths.ensure()?;
        if !sys::prepare_start(&self.paths, portable)? {
            return Err(RuntimeError::HostUnknown);
        }
        sys::remove_if_exists(&self.paths.stop_flag)?;
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.paths.log)?;
        let mut command = Command::new(binary);
        command
            .arg("--data-root")
            .arg(&self.paths.data_root)
            .arg("--engine-dict")
            .arg(&self.paths.engine_dict)
            .current_dir(&self.paths.runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .creation_flags(CREATE_NO_WINDOW);
        if portable {
            command
                .args(["--popup-backend", "rust", "--title-backend", "rust"])
                .env_remove("AELOC_LANGUAGE_AGENT");
        }
        let mut child = command.spawn()?;
        let pid = child.id();
        let identity = match sys::process_identity(pid) {
            Ok(Some(identity)) => identity,
            _ => {
                let detail = startup_detail(&self.paths, "无法读取新进程身份");
                return Err(RuntimeError::StartupFailed(detail));
            }
        };
        if let Err(error) = sys::write_start_record(&self.paths, &identity) {
            sys::write_stop_flag(&self.paths)?;
            return Err(RuntimeError::StartupFailed(format!(
                "无法写入启动占用记录：{error}"
            )));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                sys::clear_start_record(&self.paths);
                return Err(RuntimeError::StartupFailed(format!(
                    "进程提前退出（{status}）：{}",
                    startup_detail(&self.paths, "")
                )));
            }
            if let Some(status) = sys::read_status(&self.paths)
                && status.runtime_pid == pid
                && status.runtime_ctime == identity.ctime
                && status.protocol == PROTOCOL
                && status.control_ready
                && status.ready
                && matches!(sys::inspect_lock(&self.paths), LockState::Alive(_))
            {
                sys::clear_start_record(&self.paths);
                return Ok(StartReport {
                    pid,
                    ctime: identity.ctime,
                    version: version.to_owned(),
                    language_ready: status.language_ready,
                    status,
                });
            }
            if Instant::now() >= deadline {
                sys::write_stop_flag(&self.paths)?;
                let stopped = wait_process_gone(pid, Duration::from_secs(2));
                if !stopped {
                    return Err(RuntimeError::StartTimeout { pid });
                }
                sys::clear_start_record(&self.paths);
                return Err(RuntimeError::StartupFailed(format!(
                    "启动超时且进程已退出：{}",
                    startup_detail(&self.paths, "")
                )));
            }
            thread::sleep(READY_POLL);
        }
    }

    pub fn stop(&self, timeout: Duration) -> Result<StopReport, RuntimeError> {
        let snapshot = self.snapshot();
        let pid = snapshot
            .pid
            .or_else(|| sys::read_start_record(&self.paths).map(|record| record.pid))
            .unwrap_or(0);
        if !sys::runtime_in_use(&self.paths) {
            let _ = sys::cleanup_stale(&self.paths)?;
            return Ok(StopReport {
                already_stopped: true,
            });
        }
        sys::write_stop_flag(&self.paths)?;
        if pid == 0 {
            return Err(RuntimeError::HostUnknown);
        }
        if wait_process_gone(pid, timeout) {
            let _ = sys::cleanup_stale(&self.paths)?;
            return Ok(StopReport {
                already_stopped: false,
            });
        }
        Err(RuntimeError::StopTimeout { pid })
    }

    pub fn restart(
        &self,
        stop_timeout: Duration,
        start_timeout: Duration,
    ) -> Result<StartReport, RuntimeError> {
        match self.stop(stop_timeout) {
            Ok(_) | Err(RuntimeError::NotInstalled) => {}
            Err(error) => return Err(error),
        }
        self.start(start_timeout)
    }

    pub fn deploy(&self, deployment: &Deployment) -> Result<(), DeployError> {
        self.store.verify(deployment)
    }
}

fn wait_process_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match sys::process_identity(pid) {
            Err(HostGone) => return true,
            Ok(None) => {}
            Ok(Some(_)) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn startup_detail(paths: &RuntimePaths, prefix: &str) -> String {
    let tail = sys::file_tail(&paths.log, 8);
    match (prefix.is_empty(), tail.is_empty()) {
        (true, true) => String::new(),
        (true, false) => tail,
        (false, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}\n{tail}"),
    }
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}
