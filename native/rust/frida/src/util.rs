use std::{
    ffi::{CStr, CString, c_char},
    ptr,
};

use crate::{Error, ffi};

pub(crate) unsafe fn string_from_ptr(pointer: *const c_char) -> String {
    if pointer.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

pub(crate) fn cstring(context: &'static str, value: &str) -> Result<CString, Error> {
    CString::new(value).map_err(|_| Error::Nul(context))
}

pub(crate) unsafe fn take_gerror(context: &'static str, error: *mut ffi::GError) -> Option<Error> {
    if error.is_null() {
        return None;
    }
    let (domain, code, message) = unsafe {
        let value = &*error;
        (value.domain, value.code, string_from_ptr(value.message))
    };
    unsafe { ffi::g_error_free(error) };
    Some(Error::Frida {
        context,
        message: if message.is_empty() {
            "unknown Frida error".to_owned()
        } else {
            message
        },
        domain,
        code,
    })
}

pub(crate) fn check_ptr<T>(
    context: &'static str,
    pointer: *mut T,
    error: *mut ffi::GError,
) -> Result<*mut T, Error> {
    if !pointer.is_null() {
        return Ok(pointer);
    }
    Err(unsafe { take_gerror(context, error) }.unwrap_or(Error::Null(context)))
}

pub(crate) unsafe fn copy_bytes_borrowed(bytes: *mut ffi::GBytes) -> Option<Vec<u8>> {
    if bytes.is_null() {
        return None;
    }
    let mut size = 0usize;
    let data = unsafe { ffi::g_bytes_get_data(bytes, &mut size) };
    if data.is_null() || size == 0 {
        return Some(Vec::new());
    }
    Some(unsafe { std::slice::from_raw_parts(data as *const u8, size) }.to_vec())
}

pub(crate) fn pump_once() -> bool {
    unsafe { ffi::g_main_context_iteration(ptr::null_mut(), 0) != 0 }
}
