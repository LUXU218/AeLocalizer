use std::{
    io,
    path::{Path, PathBuf},
};

pub use aelocalizer_shell::profile::scope_id;
use aelocalizer_shell::{instance::cancel_standby, profile::canonical_with_missing_tail};
use thiserror::Error;

pub const HELPER_NAME: &str = "AeLocalizerStartup.exe";
const RUN_NAME: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "AeLocalizer";
const TEXT_VALUE: u32 = 1;

#[derive(Debug, Error)]
pub enum StartupError {
    #[error("请从完整的 Windows 便携包开启登录待机。")]
    Unsupported,
    #[error("缺少登录待机程序，请完整解压 Windows 便携包。")]
    MissingHelper,
    #[error("登录启动命令超过 Windows 的长度限制，请将软件移至较短路径。")]
    CommandTooLong,
    #[error("当前用户的同名登录项不属于这份配置，已保留原设置。")]
    ForeignEntry,
    #[error("修改登录项失败：{0}")]
    Windows(#[from] io::Error),
}

fn helper_path(app_exe: &Path) -> Result<PathBuf, StartupError> {
    if !app_exe.is_absolute() || app_exe.file_name().is_none() {
        return Err(StartupError::Unsupported);
    }
    let canonical = canonical_with_missing_tail(app_exe);
    let helper = canonical.with_file_name(HELPER_NAME);
    let text = helper.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        Ok(PathBuf::from(format!(r"\\{unc}")))
    } else if let Some(ordinary) = text.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(ordinary))
    } else {
        Ok(helper)
    }
}

fn command(helper: &Path, scope: &str) -> String {
    let executable = helper.to_string_lossy();
    if executable.contains([' ', '\t']) {
        format!("\"{executable}\" --wait-for-ae {scope}")
    } else {
        format!("{executable} --wait-for-ae {scope}")
    }
}

fn previous_install(entry: &str, scope: &str) -> bool {
    let suffix = format!(" --wait-for-ae {scope}");
    let Some(executable) = entry.strip_suffix(&suffix) else {
        return false;
    };
    let executable = executable
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(executable);
    let path = Path::new(executable);
    path.is_absolute()
        && path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(HELPER_NAME))
        && command(path, scope) == entry
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Leave,
    Set,
    Remove,
}

fn decide(
    enabled: bool,
    desired: &str,
    scope: &str,
    existing: Option<(u32, String)>,
) -> Result<Change, StartupError> {
    let Some((kind, value)) = existing else {
        return Ok(if enabled { Change::Set } else { Change::Leave });
    };
    if kind == TEXT_VALUE && value == desired {
        return Ok(if enabled {
            Change::Leave
        } else {
            Change::Remove
        });
    }
    if enabled && kind == TEXT_VALUE && previous_install(&value, scope) {
        return Ok(Change::Set);
    }
    Err(StartupError::ForeignEntry)
}

#[cfg(windows)]
mod windows {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr};

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
            REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
            RegSetValueExW,
        },
    };

    use super::*;

    fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain(Some(0)).collect()
    }

    struct RegistryKey(HKEY);

    impl RegistryKey {
        fn open(write: bool, create: bool) -> io::Result<Option<Self>> {
            let path = wide(RUN_NAME);
            let access = KEY_QUERY_VALUE | if write { KEY_SET_VALUE } else { 0 };
            let mut key = ptr::null_mut();
            // The registry API returns a handle owned by RegistryKey on success.
            let status = unsafe {
                if create {
                    RegCreateKeyExW(
                        HKEY_CURRENT_USER,
                        path.as_ptr(),
                        0,
                        ptr::null(),
                        REG_OPTION_NON_VOLATILE,
                        access,
                        ptr::null(),
                        &mut key,
                        ptr::null_mut(),
                    )
                } else {
                    RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key)
                }
            };
            match status {
                ERROR_SUCCESS => Ok(Some(Self(key))),
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND if !create => Ok(None),
                code => Err(io::Error::from_raw_os_error(code as i32)),
            }
        }

        fn get(&self, name: &str) -> io::Result<Option<(u32, String)>> {
            let name = wide(name);
            let mut kind = 0;
            let mut bytes = 0;
            // First query the size so a foreign value can be detected without replacing it.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    ptr::null_mut(),
                    &mut bytes,
                )
            };
            match status {
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_SUCCESS => {}
                code => return Err(io::Error::from_raw_os_error(code as i32)),
            }
            if kind != REG_SZ || bytes > 32_768 || bytes % 2 != 0 {
                return Ok(Some((kind, String::new())));
            }
            let mut raw = vec![0_u16; bytes as usize / 2];
            // The returned size may shrink between the calls.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    raw.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    raw.truncate(bytes as usize / 2);
                    while raw.last() == Some(&0) {
                        raw.pop();
                    }
                    Ok(Some((kind, String::from_utf16_lossy(&raw))))
                }
                ERROR_FILE_NOT_FOUND => Ok(None),
                code => Err(io::Error::from_raw_os_error(code as i32)),
            }
        }

        fn set(&self, name: &str, command: &str) -> io::Result<()> {
            let name = wide(name);
            let command = wide(command);
            // REG_SZ counts the terminator and takes the size in bytes.
            let status = unsafe {
                RegSetValueExW(
                    self.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    (command.len() * 2) as u32,
                )
            };
            win_result(status)
        }

        fn remove(&self, name: &str) -> io::Result<()> {
            let name = wide(name);
            // Only the app-owned value is removed after the ownership check.
            let status = unsafe { RegDeleteValueW(self.0, name.as_ptr()) };
            if status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                win_result(status)
            }
        }
    }

    impl Drop for RegistryKey {
        fn drop(&mut self) {
            // The key handle was returned by RegOpenKeyExW or RegCreateKeyExW.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn win_result(status: u32) -> io::Result<()> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    pub(super) fn read_enabled(name: &str, desired: &str) -> io::Result<bool> {
        let Some(key) = RegistryKey::open(false, false)? else {
            return Ok(false);
        };
        Ok(key
            .get(name)?
            .is_some_and(|(kind, value)| kind == REG_SZ && value == desired))
    }

    pub(super) fn change_enabled(
        name: &str,
        desired: &str,
        scope: &str,
        enabled: bool,
    ) -> Result<(), StartupError> {
        if let Some(key) = RegistryKey::open(true, enabled)? {
            match decide(enabled, desired, scope, key.get(name)?)? {
                Change::Leave => {}
                Change::Set => key.set(name, desired)?,
                Change::Remove => key.remove(name)?,
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn run_value(app_exe: &Path) -> &'static str {
    if crate::settings::is_rust_portable(app_exe) {
        "AeLocalizer-Rust"
    } else {
        RUN_VALUE
    }
}

pub fn is_enabled(data_root: &Path, app_exe: &Path) -> bool {
    #[cfg(windows)]
    {
        helper_path(app_exe).is_ok_and(|helper| {
            windows::read_enabled(run_value(app_exe), &command(&helper, &scope_id(data_root)))
                .unwrap_or(false)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (data_root, app_exe);
        false
    }
}

pub fn set_enabled(data_root: &Path, app_exe: &Path, enabled: bool) -> Result<(), StartupError> {
    #[cfg(windows)]
    {
        let helper = helper_path(app_exe)?;
        let scope = scope_id(data_root);
        let desired = command(&helper, &scope);
        if enabled {
            if !helper.is_file() {
                return Err(StartupError::MissingHelper);
            }
            if desired.encode_utf16().count() > 260 {
                return Err(StartupError::CommandTooLong);
            }
        }
        windows::change_enabled(run_value(app_exe), &desired, &scope, enabled)?;
        if !enabled {
            cancel_standby(data_root);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (data_root, app_exe, enabled);
        Err(StartupError::Unsupported)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn displaced_login_entries_can_be_reclaimed_by_same_profile() {
        let scope = "0123456789abcdef";
        let new = command(Path::new(r"C:\Program Files\AeLocalizerStartup.exe"), scope);
        let old = command(Path::new(r"D:\Old Folder\AeLocalizerStartup.exe"), scope);
        assert_eq!(decide(true, &new, scope, None).unwrap(), Change::Set);
        assert_eq!(
            decide(true, &new, scope, Some((TEXT_VALUE, new.clone()))).unwrap(),
            Change::Leave
        );
        assert_eq!(
            decide(false, &new, scope, Some((TEXT_VALUE, new.clone()))).unwrap(),
            Change::Remove
        );
        assert_eq!(
            decide(true, &new, scope, Some((TEXT_VALUE, old.clone()))).unwrap(),
            Change::Set
        );
        assert!(decide(false, &new, scope, Some((TEXT_VALUE, old.clone()))).is_err());
        for (value_type, value) in [
            (2, new.clone()),
            (TEXT_VALUE, old.replace(scope, "another-profile")),
            (TEXT_VALUE, format!("{old} --unexpected")),
            (TEXT_VALUE, old.replace(HELPER_NAME, "Other.exe")),
        ] {
            assert!(decide(true, &new, scope, Some((value_type, value.clone()))).is_err());
            assert!(decide(false, &new, scope, Some((value_type, value))).is_err());
        }
    }
}
