//! AeLocalizer platform services.

mod files;
#[cfg(windows)]
pub mod bridge;
#[cfg(windows)]
pub mod compatibility;
pub mod hosts;
pub mod maintenance;
pub mod secrets;
pub mod settings;
pub mod startup;
pub mod updater;
