use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use zip::ZipArchive;

use crate::settings;

use super::{CHUNK_SIZE, UpdateError, invalid, ordinary_component, valid_digest, verify_digest};

const EXE_NAME: &str = "AeLocalizer.exe";
const HELPER_NAME: &str = "AeLocalizerUpdate.exe";
const STAGE_PREFIX: &str = ".aeloc-update-stage-";
const RUNNER_PREFIX: &str = ".aeloc-update-runner-";
const RUNNER_MARKER: &str = "aelocalizer-update-runner";
const BACKUP_PREFIX: &str = ".aeloc-update-backup-";
const MAX_ENTRIES: usize = 100_000;
const MAX_UNPACKED: u64 = 8 * 1024 * 1024 * 1024;

pub struct StagedUpdate(TempDir);

impl StagedUpdate {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

pub struct InstallLaunch {
    pub target_dir: PathBuf,
    pub log_path: PathBuf,
    pub in_place: bool,
}

/// Verifies the same open archive that will be extracted to a fresh sibling directory.
pub fn stage_verified_archive(
    archive: &Path,
    sha256: &str,
    parent: &Path,
) -> Result<StagedUpdate, UpdateError> {
    let digest = sha256.trim();
    if !valid_digest(digest) {
        return Err(invalid("更新包缺少有效的 SHA-256 摘要"));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options.open(archive)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0_u8; CHUNK_SIZE];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    verify_digest(hasher, digest)?;
    file.seek(SeekFrom::Start(0))?;

    let mut zip = ZipArchive::new(file)?;
    if zip.len() > MAX_ENTRIES {
        return Err(invalid("更新压缩包包含过多文件"));
    }

    let staged = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(parent)?;
    let mut names = HashSet::new();
    let mut unpacked = 0_u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        if entry.is_symlink() {
            return Err(invalid("更新压缩包包含符号链接"));
        }
        let is_dir = entry.is_dir();
        let safe_name = archive_entry_path(entry.name(), is_dir)?;
        if !names.insert(safe_name.to_string_lossy().to_lowercase()) {
            return Err(invalid("更新压缩包包含重复文件"));
        }
        unpacked = unpacked
            .checked_add(entry.size())
            .filter(|size| *size <= MAX_UNPACKED)
            .ok_or_else(|| invalid("更新压缩包解压后过大"))?;
        let output = staged.path().join(safe_name);
        if is_dir {
            fs::create_dir_all(&output)?;
        } else {
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(output)?;
            let size = entry.size();
            let wrote = io::copy(&mut entry.by_ref().take(size + 1), &mut file)?;
            if wrote != size {
                return Err(invalid("更新压缩包的文件长度不符"));
            }
        }
    }
    unwrap_package(staged.path())?;
    Ok(StagedUpdate(staged))
}

fn archive_entry_path(name: &str, is_dir: bool) -> Result<PathBuf, UpdateError> {
    let name = name.replace('\\', "/");
    let trimmed = if is_dir {
        name.strip_suffix('/').unwrap_or(&name)
    } else {
        &name
    };
    let mut relative = PathBuf::new();
    for part in trimmed.split('/') {
        if !ordinary_component(part) {
            return Err(invalid("更新压缩包包含无效的文件路径"));
        }
        relative.push(part);
    }
    Ok(relative)
}

fn unwrap_package(staged: &Path) -> Result<(), UpdateError> {
    if plain_file(&staged.join(EXE_NAME)) {
        return Ok(());
    }
    let wrapped = staged.join("AeLocalizer");
    if fs::read_dir(staged)?.count() == 1 && plain_file(&wrapped.join(EXE_NAME)) {
        for child in fs::read_dir(&wrapped)? {
            let child = child?;
            fs::rename(child.path(), staged.join(child.file_name()))?;
        }
        fs::remove_dir(wrapped)?;
        return Ok(());
    }
    Err(invalid(format!("解压后找不到 {EXE_NAME}")))
}

fn plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Replaces a portable installation using explicit, same-volume sibling directories.
/// The previous installation is retained if replacement or restart cannot be rolled back.
pub fn apply_staged_update(
    staged: &Path,
    target: &Path,
    restart: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), UpdateError> {
    let parent = validate_replacement(staged, target)?;
    let _lock = crate::files::lock_file(parent, "aelocalizer-update.lock")?;
    validate_replacement(staged, target)?;
    let backup = tempfile::Builder::new()
        .prefix(BACKUP_PREFIX)
        .tempdir_in(parent)?;
    let previous = backup.path().join("installation");
    let target_exists = match fs::symlink_metadata(target) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if target_exists {
        rename_with_retry(target, &previous)?;
    }
    if let Err(error) = rename_with_retry(staged, target) {
        return rollback(backup, &previous, target, target_exists, error);
    }
    if let Err(error) = restart(&target.join(EXE_NAME)) {
        if let Err(move_error) = rename_with_retry(target, staged) {
            let backup = backup.keep();
            return Err(invalid(format!(
                "启动失败：{error}。移回新版本失败：{move_error}。备份目录：{}",
                backup.display(),
            )));
        }
        return rollback(backup, &previous, target, target_exists, error);
    }
    Ok(())
}

fn validate_replacement<'a>(staged: &Path, target: &'a Path) -> Result<&'a Path, UpdateError> {
    let target_parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid("目标目录无效"))?;
    let parent = fs::canonicalize(target_parent)?;
    let stage_parent = staged.parent().ok_or_else(|| invalid("更新暂存目录无效"))?;
    let stage_name = staged
        .file_name()
        .ok_or_else(|| invalid("更新暂存目录无效"))?;
    let target_name = target.file_name().ok_or_else(|| invalid("目标目录无效"))?;
    if fs::canonicalize(stage_parent)? != parent
        || !stage_name.to_string_lossy().starts_with(STAGE_PREFIX)
        || !ordinary_component(&target_name.to_string_lossy())
        || stage_name
            .to_string_lossy()
            .eq_ignore_ascii_case(&target_name.to_string_lossy())
        || fs::canonicalize(staged)? != parent.join(stage_name)
        || !plain_file(&staged.join(EXE_NAME))
    {
        return Err(invalid("更新暂存目录或目标目录无效"));
    }
    match fs::symlink_metadata(target) {
        Ok(metadata)
            if !metadata.is_dir()
                || fs::canonicalize(target)? != parent.join(target_name)
                || !plain_file(&target.join(EXE_NAME)) =>
        {
            return Err(invalid("目标目录已存在，且无法识别为 AeLocalizer 安装目录"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(target_parent)
}

fn rollback(
    backup: TempDir,
    previous: &Path,
    target: &Path,
    had_previous: bool,
    install_error: io::Error,
) -> Result<(), UpdateError> {
    if had_previous && let Err(restore_error) = rename_with_retry(previous, target) {
        let backup = backup.keep();
        return Err(invalid(format!(
            "更新失败：{install_error}。回滚失败：{restore_error}。备份目录：{}",
            backup.display(),
        )));
    }
    Err(invalid(format!("更新失败，已回滚：{install_error}")))
}

fn rename_with_retry(source: &Path, target: &Path) -> io::Result<()> {
    use std::{thread, time::Duration};

    for retry in 0..10 {
        match fs::rename(source, target) {
            Ok(()) => return Ok(()),
            Err(error) if retry < 9 && matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                thread::sleep(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

pub fn can_self_update(app_dir: &Path) -> bool {
    app_dir.is_dir()
        && app_dir
            .parent()
            .is_some_and(|parent| tempfile::tempfile_in(parent).is_ok())
        && tempfile::tempfile_in(app_dir).is_ok()
}

pub fn user_install_dir() -> PathBuf {
    settings::local_app_data()
        .join("Programs")
        .join("AeLocalizer")
}

pub fn launch_install(
    app_dir: &Path,
    archive: &Path,
    sha256: &str,
    data_root: &Path,
) -> Result<InstallLaunch, UpdateError> {
    launch_install_waiting_for(app_dir, archive, sha256, data_root, false, None)
}

pub fn launch_service_install(
    app_dir: &Path,
    archive: &Path,
    sha256: &str,
    data_root: &Path,
    client_pid: Option<u32>,
) -> Result<InstallLaunch, UpdateError> {
    launch_install_waiting_for(app_dir, archive, sha256, data_root, true, client_pid)
}

#[cfg(windows)]
fn launch_install_waiting_for(
    app_dir: &Path,
    archive: &Path,
    sha256: &str,
    data_root: &Path,
    require_service_exit: bool,
    client_pid: Option<u32>,
) -> Result<InstallLaunch, UpdateError> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };

    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

    let app_dir = fs::canonicalize(app_dir)?;
    let data_root = fs::canonicalize(data_root)?;
    let archive = fs::canonicalize(archive)?;
    let helper = app_dir.join(HELPER_NAME);
    if !plain_file(&app_dir.join(EXE_NAME)) || !plain_file(&helper) {
        return Err(invalid("缺少更新程序，请完整解压 Windows 便携包"));
    }
    let rust_portable = settings::is_rust_portable(&app_dir.join(EXE_NAME));
    let in_place = !data_root.starts_with(&app_dir)
        && !archive.starts_with(&app_dir)
        && can_self_update(&app_dir);
    let target_dir = if in_place {
        app_dir
    } else if rust_portable {
        user_install_dir().with_file_name("AeLocalizer-Rust")
    } else {
        user_install_dir()
    };
    let target_name = target_dir
        .file_name()
        .ok_or_else(|| invalid("目标目录无效"))?;
    let parent = target_dir.parent().ok_or_else(|| invalid("目标目录无效"))?;
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let target_dir = parent.join(target_name);
    if data_root.starts_with(&target_dir) || archive.starts_with(&target_dir) {
        return Err(invalid("更新目标目录包含当前用户数据或更新包"));
    }
    cleanup_finished_runners(&parent);
    let stage = stage_verified_archive(&archive, sha256, &parent)?;
    if rust_portable && !settings::is_rust_portable(&stage.path().join(EXE_NAME)) {
        return Err(invalid("更新包缺少 Rust 便携运行时"));
    }
    validate_replacement(stage.path(), &target_dir)?;
    let runner = tempfile::Builder::new()
        .prefix(RUNNER_PREFIX)
        .tempdir_in(&parent)?;
    let helper_copy = runner.path().join(HELPER_NAME);
    fs::copy(helper, &helper_copy)?;
    fs::write(runner.path().join(RUNNER_MARKER), RUNNER_MARKER)?;
    let log_path = data_root.join("update.log");
    let mut helper = Command::new(helper_copy);
    helper
        .arg(std::process::id().to_string())
        .arg(stage.path())
        .arg(&target_dir)
        .arg(&log_path);
    if let Some(pid) = client_pid {
        helper.arg(pid.to_string());
    } else if require_service_exit {
        helper.arg("--service");
    }
    helper
        .current_dir(runner.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    let _ = stage.0.keep();
    let _ = runner.keep();
    Ok(InstallLaunch {
        target_dir,
        log_path,
        in_place,
    })
}

#[cfg(not(windows))]
fn launch_install_waiting_for(
    _app_dir: &Path,
    _archive: &Path,
    _sha256: &str,
    _data_root: &Path,
    _require_service_exit: bool,
    _client_pid: Option<u32>,
) -> Result<InstallLaunch, UpdateError> {
    Err(invalid("仅支持 Windows 便携包更新"))
}

#[cfg(windows)]
fn cleanup_finished_runners(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(RUNNER_PREFIX)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let runner = entry.path();
        if !entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= std::time::Duration::from_secs(300))
        {
            continue;
        }
        let exe = runner.join(HELPER_NAME);
        let marker = runner.join(RUNNER_MARKER);
        if plain_file(&marker)
            && fs::read(&marker).is_ok_and(|bytes| bytes == RUNNER_MARKER.as_bytes())
            && plain_file(&exe)
            && fs::remove_file(exe).is_ok()
        {
            let _ = fs::remove_file(marker);
            let _ = fs::remove_dir(runner);
        }
    }
}

pub fn run_install_helper(
    owner_pid: u32,
    stage: &Path,
    target: &Path,
    log_path: &Path,
) -> Result<(), UpdateError> {
    run_install_helper_waiting_for(owner_pid, stage, target, log_path, false, None)
}

pub fn run_service_install_helper(
    owner_pid: u32,
    stage: &Path,
    target: &Path,
    log_path: &Path,
    client_pid: Option<u32>,
) -> Result<(), UpdateError> {
    run_install_helper_waiting_for(owner_pid, stage, target, log_path, true, client_pid)
}

#[cfg(windows)]
fn run_install_helper_waiting_for(
    owner_pid: u32,
    stage: &Path,
    target: &Path,
    log_path: &Path,
    require_service_exit: bool,
    client_pid: Option<u32>,
) -> Result<(), UpdateError> {
    use std::process::Command;

    if let Err(error) = validate_replacement(stage, target) {
        append_log(log_path, &error.to_string());
        return Err(error);
    }
    append_log(log_path, "等待应用进程退出");
    let result = wait_for_owners(owner_pid, require_service_exit, client_pid).and_then(|()| {
        append_log(log_path, &format!("开始替换 {}", target.display()));
        apply_staged_update(stage, target, |exe| {
            Command::new(exe).current_dir(target).spawn().map(|_| ())
        })
    });
    if validate_replacement(stage, target).is_ok() {
        let _ = fs::remove_dir_all(stage);
    }
    match &result {
        Ok(()) => append_log(log_path, "更新完成"),
        Err(error) => append_log(log_path, &error.to_string()),
    }
    result
}

#[cfg(not(windows))]
fn run_install_helper_waiting_for(
    _owner_pid: u32,
    _stage: &Path,
    _target: &Path,
    _log_path: &Path,
    _require_service_exit: bool,
    _client_pid: Option<u32>,
) -> Result<(), UpdateError> {
    Err(invalid("仅支持 Windows 便携包更新"))
}

#[cfg(windows)]
fn wait_for_owners(
    owner_pid: u32,
    require_service_exit: bool,
    client_pid: Option<u32>,
) -> Result<(), UpdateError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, WaitForMultipleObjects,
        },
    };

    let mut processes = Vec::new();
    for pid in std::iter::once(owner_pid).chain(client_pid) {
        if pid == 0 || pid == std::process::id() || client_pid == Some(owner_pid) {
            return Err(invalid("更新程序收到无效的应用进程 ID"));
        }
        let service = pid == owner_pid && require_service_exit;
        let access = if service {
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION
        } else {
            PROCESS_SYNCHRONIZE
        };
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                if service {
                    return Err(invalid("无法核对业务服务退出状态，放弃替换"));
                }
                continue;
            }
            return Err(error.into());
        }
        processes.push(unsafe { OwnedHandle::from_raw_handle(handle) });
    }
    if processes.is_empty() {
        return Ok(());
    }
    let handles: Vec<_> = processes.iter().map(AsRawHandle::as_raw_handle).collect();
    let wait =
        unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 1, 120_000) };
    match wait {
        WAIT_OBJECT_0 => {
            if require_service_exit {
                // The service exits successfully after completing engine restoration.
                let mut code = 0;
                if unsafe { GetExitCodeProcess(handles[0], &mut code) } == 0 {
                    return Err(io::Error::last_os_error().into());
                }
                if code != 0 {
                    return Err(invalid("业务服务未确认正常退出，放弃替换"));
                }
            }
            Ok(())
        }
        WAIT_TIMEOUT => Err(invalid("应用进程 120 秒后仍在运行，放弃替换")),
        _ => Err(io::Error::last_os_error().into()),
    }
}

#[cfg(all(test, windows))]
#[test]
fn split_update_waits_for_both_owners_and_checks_service_exit() {
    use std::{
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };

    let gated_process = |status| {
        Command::new("cmd.exe")
            .args(["/d", "/q", "/c", status])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut service = gated_process("set /p gate= & exit /b 7");
    let mut workbench = gated_process("set /p gate= & exit /b 0");
    assert!(service.try_wait().unwrap().is_none());
    assert!(workbench.try_wait().unwrap().is_none());
    let service_pid = service.id();
    let workbench_pid = workbench.id();
    let (send, result) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = send.send(wait_for_owners(service_pid, true, Some(workbench_pid)));
    });
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(service.stdin.take());
    assert_eq!(service.wait().unwrap().code(), Some(7));
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(workbench.stdin.take());
    assert!(workbench.wait().unwrap().success());
    let error = result
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("业务服务未确认正常退出"));
    waiter.join().unwrap();
}

#[cfg(all(test, windows))]
#[test]
fn headless_update_requires_successful_service_exit() {
    use std::process::{Command, Stdio};

    for status in [0, 7] {
        let mut service = Command::new("cmd.exe")
            .args(["/d", "/q", "/c", &format!("exit /b {status}")])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let result = wait_for_owners(service.id(), true, None);
        assert_eq!(service.wait().unwrap().code(), Some(status));
        if status == 0 {
            assert!(result.is_ok());
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("业务服务未确认正常退出")
            );
        }
    }
}

#[cfg(windows)]
fn append_log(path: &Path, message: &str) {
    use std::time::{SystemTime, UNIX_EPOCH};

    if let Ok(mut file) = File::options().create(true).append(true).open(path) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writeln!(file, "[{}] {message}", timestamp.as_secs());
    }
}
