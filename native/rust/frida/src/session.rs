use std::{
    ffi::{CString, c_void},
    marker::PhantomData,
    ptr::{self, NonNull},
    sync::mpsc::{self, Receiver, Sender},
};

use crate::{Error, ffi, script::Script, util};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachEvent {
    pub reason: i32,
    pub crashed: bool,
}

struct DetachSink {
    sender: Sender<DetachEvent>,
}

unsafe extern "C" fn on_detached(
    _session: *mut ffi::FridaSession,
    reason: std::ffi::c_int,
    crash: *mut ffi::FridaCrash,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let sink = unsafe { &*(user_data as *const DetachSink) };
    let _ = sink.sender.send(DetachEvent {
        reason,
        crashed: !crash.is_null(),
    });
}

unsafe extern "C" fn drop_detach_sink(pointer: *mut c_void) {
    if !pointer.is_null() {
        drop(unsafe { Box::from_raw(pointer as *mut DetachSink) });
    }
}

pub struct Session<'a> {
    pointer: Option<NonNull<ffi::FridaSession>>,
    detached: bool,
    detach_handler: Option<ffi::gulong>,
    detach_events: Receiver<DetachEvent>,
    _device: PhantomData<&'a ()>,
}

impl<'a> Session<'a> {
    pub(crate) unsafe fn from_raw(pointer: *mut ffi::FridaSession) -> Result<Self, Error> {
        let pointer = NonNull::new(pointer).ok_or(Error::Null("frida_session"))?;
        let (sender, receiver) = mpsc::channel();
        let sink = Box::new(DetachSink { sender });
        let sink_raw = Box::into_raw(sink);
        let signal = CString::new("detached").expect("static signal name");
        let handler = unsafe {
            ffi::g_signal_connect_data(
                pointer.as_ptr().cast(),
                signal.as_ptr(),
                on_detached as *mut c_void,
                sink_raw.cast(),
                Some(drop_detach_sink),
                0,
            )
        };
        if handler == 0 {
            drop(unsafe { Box::from_raw(sink_raw) });
            unsafe { ffi::g_object_unref(pointer.as_ptr().cast()) };
            return Err(Error::State("failed to connect Frida detached signal"));
        }
        Ok(Self {
            pointer: Some(pointer),
            detached: false,
            detach_handler: Some(handler),
            detach_events: receiver,
            _device: PhantomData,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pointer
            .map(|pointer| unsafe { ffi::frida_session_get_pid(pointer.as_ptr()) })
            .unwrap_or(0)
    }

    pub fn is_detached(&self) -> bool {
        self.pointer
            .map(|pointer| unsafe { ffi::frida_session_is_detached(pointer.as_ptr()) != 0 })
            .unwrap_or(true)
    }

    pub fn detach_events(&self) -> &Receiver<DetachEvent> {
        &self.detach_events
    }

    pub fn create_script<'s>(&'s self, source: &str, name: &str) -> Result<Script<'s>, Error> {
        self.create_script_with_cancel(source, name, None)
    }

    pub fn create_script_with_cancel<'s>(
        &'s self,
        source: &str,
        name: &str,
        cancel: Option<&crate::Cancellable>,
    ) -> Result<Script<'s>, Error> {
        let pointer = self
            .pointer
            .ok_or(Error::State("session is already detached"))?;
        let source = util::cstring("script source", source)?;
        let name = util::cstring("script name", name)?;

        let options = unsafe { ffi::frida_script_options_new() };
        if options.is_null() {
            return Err(Error::Null("frida_script_options_new"));
        }
        unsafe { ffi::frida_script_options_set_name(options, name.as_ptr()) };

        let mut error = ptr::null_mut();
        let cancellable = cancel.map_or(ptr::null_mut(), crate::Cancellable::as_ptr);
        let script = unsafe {
            ffi::frida_session_create_script_sync(
                pointer.as_ptr(),
                source.as_ptr(),
                options,
                cancellable,
                &mut error,
            )
        };
        unsafe { ffi::g_object_unref(options.cast()) };
        let script = util::check_ptr("frida_session_create_script_sync", script, error)?;
        unsafe { Script::from_raw(script) }
    }

    pub fn detach(self) -> Result<(), Error> {
        self.detach_with_cancel(None)
    }

    pub fn detach_with_cancel(mut self, cancel: Option<&crate::Cancellable>) -> Result<(), Error> {
        let Some(pointer) = self.pointer.take() else {
            return Ok(());
        };

        let result = if unsafe { ffi::frida_session_is_detached(pointer.as_ptr()) } != 0 {
            Ok(())
        } else {
            let mut error = ptr::null_mut();
            let cancellable = cancel.map_or(ptr::null_mut(), crate::Cancellable::as_ptr);
            unsafe { ffi::frida_session_detach_sync(pointer.as_ptr(), cancellable, &mut error) };
            match unsafe { util::take_gerror("frida_session_detach_sync", error) } {
                Some(error) => Err(error),
                None => Ok(()),
            }
        };
        if let Some(handler) = self.detach_handler.take() {
            unsafe { ffi::g_signal_handler_disconnect(pointer.as_ptr().cast(), handler) };
        }
        unsafe { ffi::g_object_unref(pointer.as_ptr().cast()) };
        self.detached = true;
        result
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let Some(pointer) = self.pointer.take() else {
            return;
        };
        if let Some(handler) = self.detach_handler.take() {
            unsafe { ffi::g_signal_handler_disconnect(pointer.as_ptr().cast(), handler) };
        }
        if !self.detached && unsafe { ffi::frida_session_is_detached(pointer.as_ptr()) } == 0 {
            let mut error = ptr::null_mut();
            unsafe {
                ffi::frida_session_detach_sync(pointer.as_ptr(), ptr::null_mut(), &mut error)
            };
            unsafe { util::take_gerror("frida_session_detach_sync", error) };
        }
        unsafe { ffi::g_object_unref(pointer.as_ptr().cast()) };
    }
}
