use std::{
    collections::{BTreeMap, btree_map::Entry},
    env,
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

use serde::Serialize;
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Com::CoTaskMemFree,
    UI::{
        Shell::{FOLDERID_ProgramFilesX64, SHGetKnownFolderPath, ShellExecuteW},
        WindowsAndMessaging::SW_HIDE,
    },
};

pub const VENDOR: &str = "Digital Anarchy";
const DISABLED: &str = ".disabled";

#[derive(Serialize)]
pub struct Issue {
    pub vendor: &'static str,
    pub path: PathBuf,
    pub level: &'static str,
    pub reason: &'static str,
    pub action: &'static str,
    pub disabled: bool,
}

pub fn issues() -> io::Result<Vec<Issue>> {
    visible_issues(&media_core()?)
}

pub fn set_enabled(path: &Path, enabled: bool, allow_elevation: bool) -> io::Result<&'static str> {
    move_plugin(&media_core()?, path, enabled, allow_elevation)
}

fn media_core() -> io::Result<PathBuf> {
    let mut value = null_mut();
    let status =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFilesX64, 0, null_mut(), &mut value) };
    if status < 0 {
        return Err(io::Error::other(format!(
            "无法定位 Program Files（{status:#x}）"
        )));
    }
    let folder = unsafe {
        let length = (0..).take_while(|&index| *value.add(index) != 0).count();
        let folder = OsString::from_wide(std::slice::from_raw_parts(value, length));
        CoTaskMemFree(value.cast());
        folder
    };
    let core = PathBuf::from(folder).join("Adobe/Common/Plug-ins/7.0/MediaCore");
    for part in core.ancestors().take(5) {
        real_directory(part)?;
    }
    Ok(core)
}

fn real_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(value) if value.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => Err(
            io::Error::new(io::ErrorKind::InvalidInput, "插件目录是重解析点"),
        ),
        Ok(value) => Ok(value.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn list(core: &Path) -> io::Result<Vec<Issue>> {
    let parked = core.with_extension("disabled");
    let mut items = Vec::new();
    for (folder, outside) in [(core, false), (&parked, true)] {
        if !real_directory(folder)? {
            continue;
        }
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            let path = entry.path();
            if !name.contains("digital anarchy") || !real_directory(&path).unwrap_or(false) {
                continue;
            }
            let disabled = outside || name.ends_with(DISABLED);
            items.push(Issue {
                vendor: VENDOR,
                path,
                level: "block",
                reason: "Digital Anarchy：未授权时可能弹出序列号对话框",
                action: if disabled { "恢复" } else { "停用" },
                disabled,
            });
        }
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

fn visible_issues(core: &Path) -> io::Result<Vec<Issue>> {
    let mut by_destination = BTreeMap::new();
    let restore_priority = |item: &Issue| {
        // An active directory owns the destination. For disabled copies, prefer
        // the one containing files over an empty directory left by an old move.
        (
            !item.disabled,
            fs::read_dir(&item.path).is_ok_and(|mut entries| entries.next().is_some()),
        )
    };
    for item in list(core)? {
        let destination = restored_name(core, &item.path)?.to_lowercase();
        match by_destination.entry(destination) {
            Entry::Vacant(entry) => {
                entry.insert(item);
            }
            Entry::Occupied(mut entry)
                if restore_priority(&item) > restore_priority(entry.get()) =>
            {
                entry.insert(item);
            }
            Entry::Occupied(_) => {}
        }
    }
    Ok(by_destination.into_values().collect())
}

fn restored_name<'a>(core: &Path, path: &'a Path) -> io::Result<&'a str> {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "插件目录名称无效"))?;
    Ok(
        if path.parent() == Some(core) && name.to_ascii_lowercase().ends_with(DISABLED) {
            &name[..name.len() - DISABLED.len()]
        } else {
            name
        },
    )
}

fn move_plugin(
    core: &Path,
    path: &Path,
    enabled: bool,
    allow_elevation: bool,
) -> io::Result<&'static str> {
    let item = list(core)?
        .into_iter()
        .find(|item| item.path == path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "找不到此兼容性插件目录"))?;
    if enabled != item.disabled {
        return Ok(if enabled {
            "插件已启用"
        } else {
            "插件已停用"
        });
    }
    match move_detected(core, &item, enabled) {
        Err(error) if allow_elevation && error.kind() == io::ErrorKind::PermissionDenied => {
            elevate_self(&item.path, enabled)
        }
        result => result,
    }
}

fn move_detected(core: &Path, item: &Issue, enabled: bool) -> io::Result<&'static str> {
    let target = if enabled {
        core.join(restored_name(core, &item.path)?)
    } else {
        // AE scans children of MediaCore even if the directory name ends in .disabled.
        let parked = core.with_extension("disabled");
        if !real_directory(&parked)? {
            match fs::create_dir(&parked) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists && real_directory(&parked)? => {
                }
                Err(error) => return Err(error),
            }
        }
        parked.join(
            item.path
                .file_name()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "插件目录名称无效"))?,
        )
    };
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "目标插件目录已存在",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::rename(&item.path, target)?;
    Ok(if enabled {
        "插件目录已恢复，重启 AE 后生效"
    } else {
        "插件目录已移出 MediaCore，重启 AE 后生效"
    })
}

fn elevate_self(path: &Path, enabled: bool) -> io::Result<&'static str> {
    let executable = env::current_exe()?;
    let mode = if enabled { "enable" } else { "disable" };
    let arguments = format!("--compat-plugin {mode} \"{}\"", path.display());
    let wide = |value: &OsStr| value.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let runas = wide(OsStr::new("runas"));
    let executable = wide(executable.as_os_str());
    let arguments = wide(OsStr::new(&arguments));
    let outcome = unsafe {
        ShellExecuteW(
            null_mut(),
            runas.as_ptr(),
            executable.as_ptr(),
            arguments.as_ptr(),
            null(),
            SW_HIDE,
        )
    };
    if outcome as isize > 32 {
        Ok("已发起管理员操作，完成后可重新检测")
    } else {
        Err(io::Error::other(format!(
            "无法启动管理员操作（{}）",
            outcome as isize
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_only_a_known_plugin_and_restores_it_without_overwriting() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let core = temp.path().join("MediaCore");
        let digital = core.join("Digital Anarchy");
        let other = core.join("Other Vendor");
        fs::create_dir_all(&digital)?;
        fs::create_dir_all(&other)?;
        fs::write(digital.join("marker"), b"original")?;
        assert!(move_plugin(&core, &other, false, false).is_err());
        move_plugin(&core, &digital, false, false)?;
        let item = list(&core)?.remove(0);
        assert!(item.disabled && !digital.exists() && other.is_dir());
        fs::create_dir(&digital)?;
        assert_eq!(
            move_plugin(&core, &item.path, true, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_dir(&digital)?;
        move_plugin(&core, &item.path, true, false)?;
        assert_eq!(fs::read(digital.join("marker"))?, b"original");
        assert!(!list(&core)?.remove(0).disabled);
        Ok(())
    }

    #[test]
    fn lists_one_recovery_action_for_the_same_destination() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let core = temp.path().join("MediaCore");
        let parked = core.with_extension("disabled");
        let legacy = core.join("Digital Anarchy.disabled");
        let empty_copy = parked.join("digital anarchy");
        let separate = parked.join("Digital Anarchy Tools");
        fs::create_dir_all(&legacy)?;
        fs::create_dir_all(&empty_copy)?;
        fs::create_dir_all(&separate)?;
        fs::write(legacy.join("Effect.aex"), b"plugin")?;

        let items = visible_issues(&core)?;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].path, legacy);
        assert!(items[0].disabled);
        assert_eq!(items[1].path, separate);

        move_plugin(&core, &items[0].path, true, false)?;
        let restored = core.join("Digital Anarchy");
        let items = visible_issues(&core)?;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].path, restored);
        assert!(!items[0].disabled);
        assert!(restored.join("Effect.aex").is_file());
        assert!(empty_copy.is_dir());
        Ok(())
    }
}
