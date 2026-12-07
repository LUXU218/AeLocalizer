use std::{
    ffi::{CString, c_void},
    marker::PhantomData,
    ptr::{self, NonNull},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    Error, ffi,
    rpc::{RpcClient, RpcPending},
    util,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptMessage {
    pub json: String,
    pub data: Option<Vec<u8>>,
}

struct MessageSink {
    sender: Sender<ScriptMessage>,
    rpc: Arc<RpcPending>,
}

unsafe extern "C" fn on_message(
    _script: *mut ffi::FridaScript,
    json: *const std::ffi::c_char,
    data: *mut ffi::GBytes,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let sink = unsafe { &*(user_data as *const MessageSink) };
    let json = unsafe { util::string_from_ptr(json) };
    if sink.rpc.handle_message(&json) {
        return;
    }
    let message = ScriptMessage {
        json,
        data: unsafe { util::copy_bytes_borrowed(data) },
    };
    let _ = sink.sender.send(message);
}

unsafe extern "C" fn drop_message_sink(pointer: *mut c_void) {
    if !pointer.is_null() {
        drop(unsafe { Box::from_raw(pointer as *mut MessageSink) });
    }
}

pub struct Script<'a> {
    pointer: Option<NonNull<ffi::FridaScript>>,
    loaded: bool,
    message_handler: Option<ffi::gulong>,
    messages: Receiver<ScriptMessage>,
    rpc: Arc<RpcPending>,
    _session: PhantomData<&'a ()>,
}

impl<'a> Script<'a> {
    pub(crate) unsafe fn from_raw(pointer: *mut ffi::FridaScript) -> Result<Self, Error> {
        let pointer = NonNull::new(pointer).ok_or(Error::Null("frida_script"))?;
        let (sender, receiver) = mpsc::channel();
        let rpc = Arc::new(RpcPending::default());
        let sink = Box::new(MessageSink {
            sender,
            rpc: Arc::clone(&rpc),
        });
        let sink_raw = Box::into_raw(sink);
        let signal = CString::new("message").expect("static signal name");
        let handler = unsafe {
            ffi::g_signal_connect_data(
                pointer.as_ptr().cast(),
                signal.as_ptr(),
                on_message as *mut c_void,
                sink_raw.cast(),
                Some(drop_message_sink),
                0,
            )
        };
        if handler == 0 {
            drop(unsafe { Box::from_raw(sink_raw) });
            unsafe { ffi::g_object_unref(pointer.as_ptr().cast()) };
            return Err(Error::State("failed to connect Frida message signal"));
        }
        Ok(Self {
            pointer: Some(pointer),
            loaded: false,
            message_handler: Some(handler),
            messages: receiver,
            rpc,
            _session: PhantomData,
        })
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn is_destroyed(&self) -> bool {
        self.pointer
            .map(|pointer| unsafe { ffi::frida_script_is_destroyed(pointer.as_ptr()) != 0 })
            .unwrap_or(true)
    }

    pub fn load(&mut self) -> Result<(), Error> {
        self.load_with_cancel(None)
    }

    pub fn load_with_cancel(&mut self, cancel: Option<&crate::Cancellable>) -> Result<(), Error> {
        if self.loaded {
            return Err(Error::State("script is already loaded"));
        }
        let pointer = self.pointer.ok_or(Error::Null("frida_script"))?;
        let mut error = ptr::null_mut();
        let cancellable = cancel.map_or(ptr::null_mut(), crate::Cancellable::as_ptr);
        unsafe { ffi::frida_script_load_sync(pointer.as_ptr(), cancellable, &mut error) };
        if let Some(error) = unsafe { util::take_gerror("frida_script_load_sync", error) } {
            return Err(error);
        }
        self.loaded = true;
        Ok(())
    }

    pub fn unload(&mut self) -> Result<(), Error> {
        self.unload_with_cancel(None)
    }

    pub fn unload_with_cancel(&mut self, cancel: Option<&crate::Cancellable>) -> Result<(), Error> {
        if !self.loaded {
            return Ok(());
        }
        let pointer = self.pointer.ok_or(Error::Null("frida_script"))?;
        let mut error = ptr::null_mut();
        let cancellable = cancel.map_or(ptr::null_mut(), crate::Cancellable::as_ptr);
        unsafe { ffi::frida_script_unload_sync(pointer.as_ptr(), cancellable, &mut error) };
        if let Some(error) = unsafe { util::take_gerror("frida_script_unload_sync", error) } {
            return Err(error);
        }
        self.loaded = false;
        Ok(())
    }

    pub fn wait_for_message(&self, timeout: Duration) -> Result<ScriptMessage, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(message) = self.try_next_message()? {
                return Ok(message);
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout("script message"));
            }
            util::pump_once();
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Non-blocking message drain used by the native actor loop. The actor
    /// owns pumping; this method never sleeps.
    pub fn try_next_message(&self) -> Result<Option<ScriptMessage>, Error> {
        match self.messages.try_recv() {
            Ok(message) => Ok(Some(message)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err(Error::State("script message channel disconnected"))
            }
        }
    }

    pub fn post(&self, json: &str) -> Result<(), Error> {
        if !self.loaded {
            return Err(Error::State("script is not loaded"));
        }
        if self.is_destroyed() {
            return Err(Error::State("script is destroyed"));
        }
        let pointer = self.pointer.ok_or(Error::Null("frida_script"))?;
        let json = util::cstring("script post JSON", json)?;
        unsafe { ffi::frida_script_post(pointer.as_ptr(), json.as_ptr(), ptr::null_mut()) };
        Ok(())
    }

    pub(crate) fn post_value(&self, value: &Value) -> Result<(), Error> {
        let json = serde_json::to_string(value)?;
        self.post(&json)
    }

    pub(crate) fn rpc_pending(&self) -> Arc<RpcPending> {
        Arc::clone(&self.rpc)
    }

    pub fn rpc_client(&self) -> Result<RpcClient<'_>, Error> {
        if !self.loaded {
            return Err(Error::State("script is not loaded"));
        }
        Ok(RpcClient::new(self))
    }
}

impl Drop for Script<'_> {
    fn drop(&mut self) {
        let Some(pointer) = self.pointer.take() else {
            return;
        };
        if self.loaded {
            let mut error = ptr::null_mut();
            unsafe { ffi::frida_script_unload_sync(pointer.as_ptr(), ptr::null_mut(), &mut error) };
            unsafe { util::take_gerror("frida_script_unload_sync", error) };
            self.loaded = false;
        }
        if let Some(handler) = self.message_handler.take() {
            unsafe { ffi::g_signal_handler_disconnect(pointer.as_ptr().cast(), handler) };
        }
        unsafe { ffi::g_object_unref(pointer.as_ptr().cast()) };
    }
}
