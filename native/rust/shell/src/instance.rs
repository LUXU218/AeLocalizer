use std::path::Path;

use crate::profile::scope_id;

pub fn ui_mutex_name(scope: &str) -> String {
    format!(r"Local\AeLocalizer.UI.{scope}")
}

pub fn standby_event_name(scope: &str) -> String {
    format!(r"Local\AeLocalizer.Standby.{scope}")
}

#[cfg(windows)]
mod windows {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr};

    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, SetLastError,
        },
        System::Threading::{CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent},
        UI::WindowsAndMessaging::{
            EnumWindows, GetPropW, IsIconic, IsWindowVisible, PostMessageW, RegisterWindowMessageW,
            RemovePropW, SW_RESTORE, SetForegroundWindow, SetPropW, ShowWindowAsync,
        },
    };

    use super::{standby_event_name, ui_mutex_name};

    fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn cancel(scope: &str) {
        let name = wide(standby_event_name(scope));
        // A missing standby event means there is no helper to cancel.
        unsafe {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
            if !event.is_null() {
                SetEvent(event);
                CloseHandle(event);
            }
        }
    }

    pub struct UiLease {
        mutex: HANDLE,
        marker: Vec<u16>,
        hwnd: HWND,
    }

    impl UiLease {
        pub fn publish_window(&mut self, hwnd: isize) -> bool {
            if self.mutex.is_null() || hwnd == 0 {
                return false;
            }
            let hwnd = hwnd as HWND;
            // HWND is the main window handle supplied by the caller.
            unsafe {
                if SetPropW(hwnd, self.marker.as_ptr(), 1 as HANDLE) == 0 {
                    return false;
                }
                if !self.hwnd.is_null() && self.hwnd != hwnd {
                    RemovePropW(self.hwnd, self.marker.as_ptr());
                }
            }
            self.hwnd = hwnd;
            true
        }
    }

    impl Drop for UiLease {
        fn drop(&mut self) {
            // Keep the named mutex open for the window lifetime.
            unsafe {
                if !self.hwnd.is_null() {
                    RemovePropW(self.hwnd, self.marker.as_ptr());
                }
                if !self.mutex.is_null() {
                    CloseHandle(self.mutex);
                }
            }
        }
    }

    pub(super) fn acquire(scope: &str, automatic: bool) -> Option<UiLease> {
        let marker = wide(format!("AeLocalizer.UI.{scope}"));
        let mutex_name = wide(ui_mutex_name(scope));
        // The handle represents ownership even without acquiring the mutex.
        let (mutex, creation) = unsafe {
            SetLastError(0);
            let mutex = CreateMutexW(ptr::null(), 0, mutex_name.as_ptr());
            (mutex, GetLastError())
        };
        if mutex.is_null() && automatic {
            return None;
        }
        if !mutex.is_null() && creation == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(mutex) };
            return None;
        }
        Some(UiLease {
            mutex,
            marker,
            hwnd: ptr::null_mut(),
        })
    }

    struct WindowSearch<'a> {
        marker: &'a [u16],
        found: HWND,
    }

    unsafe extern "system" fn find_window(hwnd: HWND, parameter: LPARAM) -> i32 {
        // EnumWindows passes the original parameter back synchronously.
        let search = unsafe { &mut *(parameter as *mut WindowSearch<'_>) };
        if unsafe { GetPropW(hwnd, search.marker.as_ptr()) }.is_null() {
            return 1;
        }
        search.found = hwnd;
        0
    }

    pub(super) fn activate(scope: &str) -> bool {
        let marker = wide(format!("AeLocalizer.UI.{scope}"));
        let mut search = WindowSearch {
            marker: &marker,
            found: ptr::null_mut(),
        };
        // The callback only borrows search during this EnumWindows call.
        unsafe {
            EnumWindows(
                Some(find_window),
                (&mut search as *mut WindowSearch<'_>) as LPARAM,
            );
            if search.found.is_null() {
                return false;
            }
            if IsWindowVisible(search.found) == 0 {
                let message = restore_message();
                return message != 0 && PostMessageW(search.found, message, 0, 0) != 0;
            }
            if IsIconic(search.found) != 0 {
                ShowWindowAsync(search.found, SW_RESTORE);
            }
            SetForegroundWindow(search.found) != 0
        }
    }

    pub(super) fn restore_message() -> u32 {
        let name = wide("AeLocalizer.RestoreWindow");
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    }
}

#[cfg(windows)]
pub use windows::UiLease;

#[cfg(not(windows))]
pub struct UiLease;

#[cfg(not(windows))]
impl UiLease {
    pub fn publish_window(&mut self, _hwnd: isize) -> bool {
        true
    }
}

pub fn acquire_ui(data_root: &Path, automatic: bool) -> Option<UiLease> {
    #[cfg(windows)]
    {
        windows::acquire(&scope_id(data_root), automatic)
    }
    #[cfg(not(windows))]
    {
        let _ = (data_root, automatic);
        Some(UiLease)
    }
}

pub fn activate_ui(data_root: &Path) -> bool {
    #[cfg(windows)]
    {
        windows::activate(&scope_id(data_root))
    }
    #[cfg(not(windows))]
    {
        let _ = data_root;
        false
    }
}

pub fn restore_message() -> u32 {
    #[cfg(windows)]
    return windows::restore_message();
    #[cfg(not(windows))]
    0
}

pub fn cancel_standby(data_root: &Path) {
    #[cfg(windows)]
    windows::cancel(&scope_id(data_root));
    #[cfg(not(windows))]
    let _ = data_root;
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_ui_lease_is_scoped_to_the_profile() {
        let temp = tempfile::tempdir().unwrap();
        let lease = acquire_ui(temp.path(), false).unwrap();
        assert!(acquire_ui(temp.path(), true).is_none());
        assert!(acquire_ui(&temp.path().join("different"), true).is_some());
        drop(lease);
        assert!(acquire_ui(temp.path(), true).is_some());
    }
}
