//! Read-only identity and window status for running After Effects hosts.

use std::{io, path::PathBuf};

pub mod rescue;
#[cfg(windows)]
mod windows_editor;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeHost {
    pub pid: u32,
    pub image: PathBuf,
    /// Windows process creation FILETIME. Use with the PID to identify one run.
    pub creation_time: u64,
    pub version: Option<String>,
    pub editor_visible: bool,
    pub foreground: bool,
}

/// One AE editor selected by a user gesture, with its process and main window pinned.
#[cfg(windows)]
#[derive(Clone)]
pub struct EditorTarget {
    host: AeHost,
    window: isize,
}

#[cfg(windows)]
impl EditorTarget {
    pub fn foreground() -> Option<Self> {
        windows::foreground_editor()
    }

    pub fn host(&self) -> &AeHost {
        &self.host
    }

    pub(crate) fn verified_window(&self) -> Option<isize> {
        windows::verify_editor(self)
    }
}

/// Read the four-field file version of an executable or DLL.
pub fn file_version(image: &std::path::Path) -> Option<String> {
    #[cfg(windows)]
    {
        windows::file_version(image)
    }
    #[cfg(not(windows))]
    {
        let _ = image;
        None
    }
}

/// List running After Effects processes in PID order, including those still starting.
pub fn discover() -> io::Result<Vec<AeHost>> {
    #[cfg(windows)]
    return windows::discover();
    #[cfg(not(windows))]
    Ok(Vec::new())
}

/// Return the After Effects process that owns the current foreground window.
pub fn foreground() -> Option<AeHost> {
    #[cfg(windows)]
    return windows::foreground();
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
pub(crate) fn verified_editor_window(expected: &AeHost, foreground_only: bool) -> Option<isize> {
    let current = if foreground_only {
        foreground()?
    } else {
        discover()
            .ok()?
            .into_iter()
            .find(|host| host.pid == expected.pid)?
    };
    if !current.editor_visible
        || current.pid != expected.pid
        || current.image != expected.image
        || current.creation_time != expected.creation_time
    {
        return None;
    }
    windows_editor::editor_windows()
        .into_iter()
        .find_map(|(window, pid)| (pid == current.pid).then_some(window as isize))
}

/// Check for an After Effects editor on the current desktop without reading file versions.
pub fn has_visible_editor() -> bool {
    #[cfg(windows)]
    return windows_editor::has_visible_editor();
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
mod windows {
    use std::{
        ffi::OsString,
        mem::size_of,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{ERROR_NO_MORE_FILES, FILETIME, HWND, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::GetProcessTimes,
        },
        UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::GetForegroundWindow},
    };

    use super::{
        AeHost, EditorTarget, io,
        windows_editor::{
            IMAGE_NAME, application_pid, application_windows, editor_windows, is_live,
            open_process, window_pid,
        },
    };

    fn describe_process(pid: u32, editor_visible: bool, foreground: bool) -> Option<AeHost> {
        let (handle, image) = open_process(pid)?;
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        if unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return None;
        }
        let creation_time =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let version = file_version(&image);
        is_live(&handle).then_some(AeHost {
            pid,
            image,
            creation_time,
            version,
            editor_visible,
            foreground,
        })
    }

    pub(super) fn file_version(image: &Path) -> Option<String> {
        let image: Vec<_> = image.as_os_str().encode_wide().chain(Some(0)).collect();
        let length = unsafe { GetFileVersionInfoSizeW(image.as_ptr(), ptr::null_mut()) };
        if length == 0 {
            return None;
        }
        let mut buffer = vec![0_u8; length as usize];
        if unsafe { GetFileVersionInfoW(image.as_ptr(), 0, length, buffer.as_mut_ptr().cast()) }
            == 0
        {
            return None;
        }

        let root = [u16::from(b'\\'), 0];
        let mut value = ptr::null_mut();
        let mut length = 0;
        let size = size_of::<VS_FIXEDFILEINFO>();
        if unsafe {
            VerQueryValueW(
                buffer.as_ptr().cast(),
                root.as_ptr(),
                &mut value,
                &mut length,
            )
        } == 0
            || (length as usize) < size
        {
            return None;
        }
        let offset = value.addr().checked_sub(buffer.as_ptr().addr())?;
        if offset.checked_add(size)? > buffer.len() {
            return None;
        }
        // The version data resides in the live buffer and may be unaligned.
        let info = unsafe { value.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
        if info.dwSignature != 0xFEEF04BD {
            return None;
        }
        Some(format!(
            "{}.{}.{}.{}",
            info.dwFileVersionMS >> 16,
            info.dwFileVersionMS & 0xffff,
            info.dwFileVersionLS >> 16,
            info.dwFileVersionLS & 0xffff,
        ))
    }

    fn after_fx_pids() -> io::Result<Vec<u32>> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut pids = Vec::new();
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            let length = entry.szExeFile.iter().position(|&word| word == 0);
            if let Some(length) = length
                && OsString::from_wide(&entry.szExeFile[..length]).eq_ignore_ascii_case(IMAGE_NAME)
            {
                pids.push(entry.th32ProcessID);
            }
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
            Ok(pids)
        } else {
            Err(error)
        }
    }

    pub(super) fn discover() -> io::Result<Vec<AeHost>> {
        let mut pids = after_fx_pids()?;
        pids.sort_unstable();
        let editors = editor_windows();
        let foreground = window_pid(unsafe { GetForegroundWindow() });
        Ok(pids
            .into_iter()
            .filter_map(|pid| {
                let editor_visible = editors.iter().any(|&(_, owner)| owner == pid);
                describe_process(pid, editor_visible, foreground == Some(pid))
            })
            .collect())
    }

    pub(super) fn foreground() -> Option<AeHost> {
        let window = unsafe { GetForegroundWindow() };
        let pid = window_pid(window)?;
        let editor_visible = editor_windows().iter().any(|&(_, owner)| owner == pid);
        let host = describe_process(pid, editor_visible, true)?;
        (unsafe { GetForegroundWindow() } == window && window_pid(window) == Some(pid))
            .then_some(host)
    }

    pub(super) fn foreground_editor() -> Option<EditorTarget> {
        let window = unsafe { GetForegroundWindow() };
        let pid = window_pid(window)?;
        if main_window(pid)? != window {
            return None;
        }
        let host = describe_process(pid, true, true)?;
        (unsafe { GetForegroundWindow() } == window && window_pid(window) == Some(host.pid))
            .then_some(EditorTarget {
                host,
                window: window as isize,
            })
    }

    fn main_window(pid: u32) -> Option<HWND> {
        let window = unique_window(application_windows(), pid)?;
        (unsafe { IsWindowEnabled(window) } != 0 && application_pid(window) == Some(pid))
            .then_some(window)
    }

    fn unique_window(windows: impl IntoIterator<Item = (HWND, u32)>, pid: u32) -> Option<HWND> {
        let mut windows = windows.into_iter().filter(|&(_, owner)| owner == pid);
        let (window, _) = windows.next()?;
        windows.next().is_none().then_some(window)
    }

    pub(super) fn verify_editor(target: &EditorTarget) -> Option<isize> {
        let host = describe_process(target.host.pid, true, false)?;
        if host.creation_time != target.host.creation_time || host.image != target.host.image {
            return None;
        }
        let window = main_window(host.pid)? as isize;
        (window == target.window).then_some(window)
    }

    #[cfg(test)]
    mod tests {
        use std::path::PathBuf;

        use super::*;

        #[test]
        fn an_editor_target_requires_one_main_window_in_the_original_process() {
            let original = 1 as HWND;
            let other = 2 as HWND;
            assert_eq!(
                unique_window([(original, 12), (other, 20)], 12),
                Some(original)
            );
            assert_eq!(unique_window([(other, 20)], 12), None);
            assert_eq!(unique_window([(original, 12), (other, 12)], 12), None);
        }

        #[test]
        fn reads_all_four_version_fields_from_a_windows_executable() {
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
            let version = file_version(&windows.join("System32").join("cmd.exe")).unwrap();
            let fields: Vec<_> = version.split('.').collect();
            assert_eq!(fields.len(), 4);
            assert!(fields.iter().all(|field| field.parse::<u16>().is_ok()));
        }
    }
}
