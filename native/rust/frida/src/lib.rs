//! Safe, minimal wrappers around the Frida Core C API used by AeLocalizer.
//!
//! This crate deliberately does not know about AE, the workbench UI, or the
//! managed-guard protocol. It is the P2.1 compatibility layer: one runtime,
//! local device access, sessions, script messages, and synchronous RPC calls.

#[cfg(all(windows, target_env = "msvc"))]
#[cfg(all(windows, target_env = "msvc"))]
mod cancel;
#[cfg(all(windows, target_env = "msvc"))]
mod device;
#[cfg(all(windows, target_env = "msvc"))]
mod error;
#[cfg(all(windows, target_env = "msvc"))]
mod ffi;
#[cfg(all(windows, target_env = "msvc"))]
mod rpc;
#[cfg(all(windows, target_env = "msvc"))]
mod runtime;
#[cfg(all(windows, target_env = "msvc"))]
mod script;
#[cfg(all(windows, target_env = "msvc"))]
mod session;
#[cfg(all(windows, target_env = "msvc"))]
mod util;

#[cfg(all(windows, target_env = "msvc"))]
pub use cancel::Cancellable;
#[cfg(all(windows, target_env = "msvc"))]
pub use device::{Device, DeviceManager};
#[cfg(all(windows, target_env = "msvc"))]
pub use error::Error;
#[cfg(all(windows, target_env = "msvc"))]
pub use rpc::RpcClient;
#[cfg(all(windows, target_env = "msvc"))]
pub use runtime::Runtime;
#[cfg(all(windows, target_env = "msvc"))]
pub use script::{Script, ScriptMessage};
#[cfg(all(windows, target_env = "msvc"))]
pub use session::{DetachEvent, Session};

/// The single Rust-side Frida version declaration.
///
/// `build.rs` copies this from `version.txt`; `Runtime::new` rejects a linked
/// Frida core whose runtime version differs. Update `version.txt` and the
/// matching DevKit together when upgrading.
pub const FRIDA_VERSION: &str = env!("AELOCALIZER_FRIDA_VERSION");

/// Pump the default GLib main context once without blocking.
#[cfg(all(windows, target_env = "msvc"))]
pub fn pump_once() -> bool {
    util::pump_once()
}
