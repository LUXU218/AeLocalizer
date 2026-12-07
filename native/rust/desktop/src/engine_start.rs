use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use aelocalizer_core::inventory::Inventory;
use aelocalizer_engine_api::{EngineBackend, EngineStatus, HostIdentity, RustGuardBackend};
use aelocalizer_guard_runtime::{GuardRuntime, RuntimeError, sys};
use aelocalizer_platform::{hosts, maintenance, settings};
use aelocalizer_translation::CancellationToken;
use serde::Serialize;

use crate::{Error, live_engine};

pub(crate) struct StartReceipt {
    pub generation: u64,
    pub timing: StartTiming,
    target: HostIdentity,
    guard: sys::HostIdentity,
    submitted: Instant,
}

impl StartReceipt {
    pub fn awaiting_ack(
        &self,
        status: &EngineStatus,
        discovered: Option<&[hosts::AeHost]>,
    ) -> bool {
        status.generation < self.generation
            && status.runtime_pid == Some(self.guard.pid)
            && status.runtime_ctime == Some(self.guard.ctime)
            && self.submitted.elapsed() < Duration::from_secs(8)
            && target_is_live(&self.target, discovered)
    }
}

pub(crate) struct PreparedStart {
    pub launched: Option<LaunchedGuard>,
    identity: HostIdentity,
    guard: sys::HostIdentity,
    previous_generation: u64,
    timing: StartTiming,
}

#[derive(Clone)]
pub(crate) struct LaunchedGuard {
    root: PathBuf,
    identity: sys::HostIdentity,
}

impl LaunchedGuard {
    pub fn stop(self) -> Result<(), Error> {
        let runtime = GuardRuntime::new(&self.root, Some(self.root.join("engine_dict")));
        if owns_identity(&runtime, &self.identity) {
            runtime
                .stop(Duration::from_secs(40))
                .map_err(|error| Error::Engine(format!("Rust 引擎停止失败：{error}")))?;
        }
        Ok(())
    }
}

impl PreparedStart {
    pub fn submit(
        &mut self,
        root: &Path,
        inventory: Option<&Inventory>,
        generation: u64,
    ) -> Result<StartReceipt, Error> {
        let runtime = GuardRuntime::new(root, Some(root.join("engine_dict")));
        if !owns_identity(&runtime, &self.guard) {
            return Err(Error::Input("Rust 引擎已退出，请重试"));
        }
        if !target_is_live(&self.identity, None) {
            return Err(Error::Input("AE 实例已变更，请重新启动引擎"));
        }
        let started = Instant::now();
        let backend = RustGuardBackend::new(root);
        let generation = request_channels(
            &backend,
            &self.identity,
            requested_channels(inventory),
            generation.max(self.previous_generation),
        )?;
        self.timing.request_us = elapsed_us(started);
        Ok(StartReceipt {
            generation,
            timing: std::mem::take(&mut self.timing),
            target: self.identity.clone(),
            guard: self.guard.clone(),
            submitted: Instant::now(),
        })
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StartTiming {
    target_us: u64,
    module_verify_us: u64,
    dictionary_us: u64,
    guard_verify_us: u64,
    guard_ready_us: u64,
    request_us: u64,
}

pub(crate) fn prepare(
    root: &Path,
    inventory: Option<&Inventory>,
    reconnect_target: Option<HostIdentity>,
    publish: impl FnOnce(&Inventory) -> Result<(), Error>,
    cancel: &CancellationToken,
) -> Result<Option<PreparedStart>, Error> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let mut timing = StartTiming::default();
    let started = Instant::now();
    if let Some(peer) = settings::legacy_peer(root)
        && sys::runtime_in_use(GuardRuntime::new(peer, None).paths())
    {
        return Err(Error::Input(
            "正式版汉化引擎正在运行，请先在正式版中停止引擎",
        ));
    }
    let directory = live_engine::GuardPackage::directory()
        .filter(|dir| dir.is_dir())
        .ok_or(Error::Input("此工作台目录缺少便携包的 Rust 引擎"))?;
    let runtime = GuardRuntime::new(root, Some(root.join("engine_dict")));
    let backend = RustGuardBackend::new(root);
    let guard_image = directory.join(aelocalizer_guard_runtime::HOST_BINARY);
    let mut current_guard = runtime_identity(&runtime).filter(|owner| {
        sys::normalize_image(&owner.image) == sys::normalize_image(&guard_image.to_string_lossy())
    });
    if current_guard.is_none() && sys::runtime_in_use(runtime.paths()) {
        return Err(Error::Input("当前配置已有汉化引擎运行，请先在原工作台停止"));
    }
    let status = if current_guard.is_some() {
        backend
            .status()
            .map_err(|error| Error::Engine(error.to_string()))?
    } else {
        None
    };
    if status.as_ref().is_some_and(|status| status.mode == "stop") {
        return Err(Error::Input("引擎正在恢复原文，请稍候"));
    }
    let identity = if let Some(expected) = reconnect_target {
        if !target_is_live(&expected, None) {
            return Err(Error::Input("AE 实例已变更，请重新启动引擎"));
        }
        expected
    } else {
        target(inventory, status.as_ref())?
    };
    let inventory = inventory.ok_or(Error::Input("请先扫描插件"))?;
    timing.target_us = elapsed_us(started);
    if status.as_ref().and_then(|status| status.host.as_ref()) != Some(&identity) {
        let started = Instant::now();
        maintenance::verify_modules(root, &inventory.ae_version, Path::new(&identity.image))?;
        timing.module_verify_us = elapsed_us(started);
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let started = Instant::now();
    publish(inventory)?;
    timing.dictionary_us = elapsed_us(started);
    let mut launched = None;
    if current_guard.is_none() {
        let started = Instant::now();
        let package = live_engine::GuardPackage::verify(&directory)?;
        timing.guard_verify_us = elapsed_us(started);
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let started = Instant::now();
        let result =
            runtime.start_portable(&package.binary, &package.version, Duration::from_secs(10));
        let started_guard = match result {
            Ok(report) => sys::HostIdentity {
                pid: report.pid,
                ctime: report.ctime,
                image: package.binary.to_string_lossy().into_owned(),
            },
            Err(error) => {
                if let RuntimeError::StartTimeout { pid } = &error
                    && let Some(record) =
                        sys::read_start_record(runtime.paths()).filter(|record| record.pid == *pid)
                {
                    let _ = LaunchedGuard {
                        root: root.into(),
                        identity: sys::HostIdentity {
                            pid: record.pid,
                            ctime: record.ctime,
                            image: package.binary.to_string_lossy().into_owned(),
                        },
                    }
                    .stop();
                }
                return Err(Error::Engine(format!("Rust 引擎启动失败：{error}")));
            }
        };
        timing.guard_ready_us = elapsed_us(started);
        launched = Some(LaunchedGuard {
            root: root.into(),
            identity: started_guard.clone(),
        });
        current_guard = Some(started_guard);
    }
    Ok(Some(PreparedStart {
        launched,
        identity,
        guard: current_guard.expect("ready guard identity"),
        previous_generation: status.as_ref().map_or(0, |status| status.generation),
        timing,
    }))
}

fn runtime_identity(runtime: &GuardRuntime) -> Option<sys::HostIdentity> {
    match sys::inspect_lock(runtime.paths()) {
        sys::LockState::Alive(owner) => Some(sys::HostIdentity {
            pid: owner.pid,
            ctime: owner.ctime,
            image: owner.image,
        }),
        _ => {
            let record = sys::read_start_record(runtime.paths())?;
            sys::process_identity(record.pid)
                .ok()
                .flatten()
                .filter(|owner| owner.ctime == record.ctime)
        }
    }
}

fn owns_identity(runtime: &GuardRuntime, expected: &sys::HostIdentity) -> bool {
    runtime_identity(runtime).is_some_and(|owner| {
        owner.pid == expected.pid
            && owner.ctime == expected.ctime
            && sys::normalize_image(&owner.image) == sys::normalize_image(&expected.image)
    })
}

pub(crate) fn target(
    inventory: Option<&Inventory>,
    status: Option<&EngineStatus>,
) -> Result<HostIdentity, Error> {
    let hosts = hosts::discover()?;
    target_among(&hosts, inventory, status)
}

pub(crate) fn target_among(
    hosts: &[hosts::AeHost],
    inventory: Option<&Inventory>,
    status: Option<&EngineStatus>,
) -> Result<HostIdentity, Error> {
    if let Some(identity) = status.and_then(|status| status.host.as_ref())
        && target_is_live(identity, Some(hosts))
    {
        return Ok(identity.clone());
    }
    let inventory = inventory.ok_or(Error::Input("请先扫描插件"))?;
    let prefix = format!(
        "{}\\",
        sys::normalize_image(&inventory.ae_root.to_string_lossy())
    );
    hosts
        .iter()
        .filter(|host| {
            host.editor_visible
                && sys::normalize_image(&host.image.to_string_lossy()).starts_with(&prefix)
        })
        .max_by_key(|host| (host.foreground, host.creation_time))
        .map(|host| HostIdentity {
            pid: host.pid,
            ctime: host.creation_time,
            image: host.image.to_string_lossy().into_owned(),
        })
        .ok_or(Error::Input("请打开此版本的 After Effects 并进入编辑窗口"))
}

pub(crate) fn target_is_live(target: &HostIdentity, discovered: Option<&[hosts::AeHost]>) -> bool {
    if let Some(hosts) = discovered {
        return hosts.iter().any(|host| {
            host.pid == target.pid
                && host.creation_time == target.ctime
                && sys::normalize_image(&host.image.to_string_lossy())
                    == sys::normalize_image(&target.image)
        });
    }
    sys::process_identity(target.pid)
        .ok()
        .flatten()
        .is_some_and(|host| {
            host.ctime == target.ctime
                && sys::normalize_image(&host.image) == sys::normalize_image(&target.image)
        })
}

pub(crate) fn requested_channels(inventory: Option<&Inventory>) -> (bool, bool) {
    let Some(inventory) = inventory else {
        return (false, false);
    };
    let mut requested = (false, false);
    for group in inventory.groups.iter().filter(|group| group.selected) {
        requested.0 |= group.channels.effect;
        requested.1 |= group.channels.language;
    }
    requested
}

pub(crate) fn request_channels(
    backend: &RustGuardBackend,
    identity: &HostIdentity,
    (effect, language): (bool, bool),
    generation: u64,
) -> Result<u64, Error> {
    let generation = generation.saturating_add(1);
    backend
        .request_channels(generation, identity, language, effect)
        .map_err(|error| Error::Engine(error.to_string()))?;
    Ok(generation)
}

fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros() as u64
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        process::{Child, Command as ProcessCommand, Stdio},
        sync::mpsc::{Sender, channel},
        thread,
    };

    use aelocalizer_core::inventory::AeInstall;
    use tempfile::tempdir;

    use super::*;
    use crate::{AfterStart, Command, EngineJob, StartJob, Workbench};

    type StartResult = Result<Option<PreparedStart>, Error>;
    const STOP_FILE: &str = "AELOC_TEST_PENDING_GUARD_STOP_FILE";
    const REQUEST_FILE: &str = "AELOC_TEST_PENDING_GUARD_REQUEST_FILE";

    fn pending_start(app: &mut Workbench) -> (Sender<StartResult>, CancellationToken) {
        let (send, result) = channel();
        let cancel = CancellationToken::default();
        app.engine_job = Some(EngineJob::Start(StartJob {
            result,
            cancel: cancel.clone(),
            next: AfterStart::None,
            show_error: true,
            launched: None,
            reconnect_target: None,
        }));
        (send, cancel)
    }

    fn reconnect_fixture(root: &Path) -> (Workbench, HostIdentity, hosts::AeHost) {
        let ae_root = root.join("ae");
        let image = ae_root.join("Support Files/AfterFX.exe");
        let mut app = Workbench::with_installs(root.into(), Vec::new(), false);
        app.inventory = Some(Inventory::from_plugins("2025", &ae_root, Vec::new()));
        let target = HostIdentity {
            pid: 501,
            ctime: 12,
            image: image.to_string_lossy().into_owned(),
        };
        let host = hosts::AeHost {
            pid: target.pid,
            image,
            creation_time: target.ctime,
            version: None,
            editor_visible: true,
            foreground: true,
        };
        (app, target, host)
    }

    fn guard_status(runtime_pid: u32, runtime_ctime: u64) -> EngineStatus {
        EngineStatus {
            protocol: "aeloc-managed-guard/1".into(),
            control_version: 1,
            control_ready: true,
            language_ready: false,
            ready: true,
            phase: "control".into(),
            mode: "off".into(),
            state: "ready".into(),
            runtime_pid: Some(runtime_pid),
            runtime_ctime: Some(runtime_ctime),
            host: None,
            request_id: String::new(),
            generation: 0,
            ack_gen: 0,
            applied_gen: 0,
            pending: false,
            error: None,
            session_lost: false,
            updated: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn reconnect_failure_throttles_only_that_process_until_healthy_or_expired() {
        let profile = tempdir().unwrap();
        let (mut app, target, host) = reconnect_fixture(profile.path());
        let (send, _) = pending_start(&mut app);
        if let Some(EngineJob::Start(start)) = app.engine_job.as_mut() {
            start.reconnect_target = Some(target.clone());
        }
        send.send(Err(Error::Input("模拟重连失败"))).ok().unwrap();
        app.finish_engine_job(false);
        assert_eq!(app.reconnect_target(None, Some(&[host.clone()])), None);

        let mut replacement = host.clone();
        replacement.creation_time += 1;
        assert_eq!(
            app.reconnect_target(None, Some(&[replacement]))
                .unwrap()
                .ctime,
            target.ctime + 1
        );
        assert_eq!(app.reconnect_target(None, Some(&[host.clone()])), None);

        let mut healthy = guard_status(801, 30);
        healthy.host = Some(target.clone());
        assert_eq!(
            app.reconnect_target(Some(&healthy), Some(&[host.clone()])),
            None
        );
        assert_eq!(
            app.reconnect_target(None, Some(&[host.clone()])),
            Some(target.clone())
        );

        app.failed_reconnects.insert(
            (target.pid, target.ctime),
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(app.reconnect_target(None, Some(&[host])), Some(target));
    }

    #[test]
    fn submitted_reconnect_deduplicates_until_ack_without_delaying_a_replacement() {
        let profile = tempdir().unwrap();
        let (mut app, target, host) = reconnect_fixture(profile.path());
        let starting = guard_status(801, 30);
        app.accept_engine_start(StartReceipt {
            generation: 2,
            timing: StartTiming::default(),
            target: target.clone(),
            guard: sys::HostIdentity {
                pid: 801,
                ctime: 30,
                image: "guard.exe".into(),
            },
            submitted: Instant::now(),
        });
        assert_eq!(
            app.reconnect_target(Some(&starting), Some(&[host.clone()])),
            None
        );
        assert_eq!(
            app.reconnect_target(None, Some(&[host.clone()])),
            Some(target.clone())
        );
        assert_eq!(
            app.reconnect_target(Some(&guard_status(801, 31)), Some(&[host.clone()])),
            Some(target.clone()),
        );

        let mut replacement = host.clone();
        replacement.pid += 1;
        assert_eq!(
            app.reconnect_target(Some(&starting), Some(&[replacement]))
                .unwrap()
                .pid,
            target.pid + 1,
        );

        let mut acknowledged = starting;
        acknowledged.host = Some(target.clone());
        acknowledged.generation = 2;
        assert_eq!(
            app.reconnect_target(Some(&acknowledged), Some(&[host.clone()])),
            None
        );
        assert_eq!(app.reconnect_target(None, Some(&[host])), Some(target));
    }

    #[test]
    fn pending_start_uses_original_error_and_serializes_version_and_reload() {
        let profile = tempdir().unwrap();
        let install = AeInstall {
            version: "2025".into(),
            root: profile.path().join("ae"),
        };
        let mut app = Workbench::with_installs(profile.path().into(), vec![install], false);
        let (send, _) = pending_start(&mut app);
        assert_eq!(app.engine_view()["session"]["starting"], true);
        assert!(app.start_engine_async(true).is_err());
        app.version = Some("2025".into());
        assert!(app.check_engine_version("2026").is_err());
        send.send(Err(Error::Input("模拟模块校验失败")))
            .ok()
            .unwrap();
        let failed = app.engine_view();
        assert_eq!(failed["session"]["startError"], "模拟模块校验失败");
        assert_eq!(failed["session"]["busy"], false);
        assert!(app.check_engine_version("2026").is_ok());

        let (send, cancel) = pending_start(&mut app);
        app.handle(Command::SaveWord {
            key: "S_Glow".into(),
            zh: "辉光".into(),
        })
        .unwrap();
        assert!(cancel.is_cancelled());
        assert!(matches!(
            app.engine_job,
            Some(EngineJob::Start(StartJob {
                next: AfterStart::Refresh,
                ..
            }))
        ));
        assert_eq!(
            app.engine_stop_async().unwrap()["session"]["stopping"],
            true
        );
        send.send(Ok(None)).ok().unwrap();
        assert_eq!(app.engine_view()["session"]["busy"], false);
        assert_eq!(
            app.handle(Command::Dictionary {
                query: "S_Glow".into()
            })
            .unwrap()["count"],
            1
        );
    }

    #[test]
    fn stop_or_exit_while_starting_never_submits_and_cleans_only_the_owned_guard() {
        let test_exe = env::current_exe().unwrap();
        let folder = live_engine::GuardPackage::directory().unwrap();
        fs::create_dir_all(&folder).unwrap();
        let binary = folder.join(aelocalizer_guard_runtime::HOST_BINARY);
        let mut fixture = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&binary)
            .unwrap();
        let _stub = StubBinary(binary.clone());
        std::io::copy(&mut fs::File::open(test_exe).unwrap(), &mut fixture).unwrap();
        drop(fixture);

        for (explicit_stop, started_here) in [(true, true), (false, true), (false, false)] {
            let profile = tempdir().unwrap();
            let mut app = Workbench::with_installs(profile.path().into(), Vec::new(), false);
            let runtime = app.engine_runtime();
            let (send, cancel) = pending_start(&mut app);
            if explicit_stop {
                let view = app.engine_stop_async().unwrap();
                assert_eq!(view["session"]["busy"], true);
                assert!(cancel.is_cancelled());
            }
            let mut child = StubChild(
                ProcessCommand::new(&binary)
                    .args([
                        "--ignored",
                        "--exact",
                        "engine_start::tests::pending_guard_stub",
                    ])
                    .env(STOP_FILE, &runtime.paths().stop_flag)
                    .env(REQUEST_FILE, &runtime.paths().request)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let owner = sys::process_identity(child.0.id()).unwrap().unwrap();
            sys::write_start_record(runtime.paths(), &owner).unwrap();
            assert!(app.owns_engine(&runtime));
            let launched = started_here.then(|| LaunchedGuard {
                root: profile.path().into(),
                identity: owner.clone(),
            });
            send.send(Ok(Some(PreparedStart {
                // The stub also provides a live identity, so a stale submission would write a request.
                identity: HostIdentity {
                    pid: owner.pid,
                    ctime: owner.ctime,
                    image: owner.image.clone(),
                },
                guard: owner,
                previous_generation: 0,
                timing: StartTiming::default(),
                launched,
            })))
            .ok()
            .unwrap();

            if explicit_stop {
                assert!(
                    !app.engine_stop().unwrap()["session"]["busy"]
                        .as_bool()
                        .unwrap()
                );
            }
            drop(app);
            assert!(!runtime.paths().request.exists());
            if !explicit_stop && !started_here {
                assert!(child.0.try_wait().unwrap().is_none());
                runtime.stop(Duration::from_secs(4)).unwrap();
            }
            assert!(child.0.wait().unwrap().success());
            assert!(!sys::runtime_in_use(runtime.paths()));
        }
    }

    #[test]
    #[ignore = "subprocess for the workbench startup test"]
    fn pending_guard_stub() {
        let Some(flag) = env::var_os(STOP_FILE).map(PathBuf::from) else {
            return;
        };
        let request = PathBuf::from(env::var_os(REQUEST_FILE).unwrap());
        let deadline = Instant::now() + Duration::from_secs(4);
        while !flag.is_file() {
            assert!(Instant::now() < deadline, "workbench did not issue STOP");
            assert!(!request.is_file(), "workbench submitted a cancelled start");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!request.is_file(), "workbench submitted a cancelled start");
    }

    struct StubBinary(PathBuf);
    impl Drop for StubBinary {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    struct StubChild(Child);
    impl Drop for StubChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
}
