//! Deployment and lifecycle boundary for the opt-in Rust guard host.
//!
//! The Python/Frida guard remains the default. This crate never touches the
//! UI, never pretends a language session is ready, and never launches the
//! development-tree binary: lifecycle calls use a verified deployment under
//! `DATA_ROOT/guard_runtime/rust`.

#![cfg(windows)]

pub mod deploy;
pub mod lifecycle;
pub mod sys;

pub use deploy::{
    CurrentPointer, DeployError, Deployment, HOST_BINARY, Installed, Manifest, RuntimeStore,
};
pub use lifecycle::{
    GuardRuntime, RuntimeError, RuntimePhase, RuntimeSnapshot, StartReport, StopReport,
};
pub use sys::{
    HostGone, HostIdentity, LockRecord, LockState, RuntimePaths, StatusSnapshot, process_identity,
    runtime_in_use,
};
