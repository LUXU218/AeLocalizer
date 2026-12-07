//! Rust runtime foundation for AeLocalizer's AE localization engine.
//!
//! Scope of this crate today: Win32 process access, build-gated layout
//! profiles, a read-only live effect registry view, name-anchored display-name
//! discovery and controlled display-cache writes. The Frida title/draw hooks
//! and the guard/session daemon are not ported yet.

mod display;
mod error;
mod live;
mod profile;
mod registry;
mod text;
mod win;

use std::path::Path;

pub use aelocalizer_platform::hosts::{AeHost, discover as discover_hosts};
pub use display::{DisplayHead, read_display, read_head, write_display};
pub use error::{Error, Result};
pub use live::{Layout, LiveSession, Slot, SlotKind};
pub use profile::{
    Profile, candidates, default_encoding_for, get_profile, is_supported, load_local,
    local_profiles_path, match_encoding, mismatch_text, supported_text, year_of,
};
pub use registry::{Registry, RegistryRecord, RegistrySnapshot};
pub use win::{
    MAX_USER_ADDRESS, Module, Process, Region, ansi_code_page, digest_file, elevated,
    elevation_mismatch, file_version, own_pid,
};

/// Read-only readiness report for one running AE host.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDiagnostic {
    pub pid: u32,
    pub image: String,
    pub version: Option<String>,
    pub flt_present: bool,
    pub tdb_present: bool,
    pub flt_sha256: Option<String>,
    pub profile_version: Option<String>,
    pub profile_encoding: Option<String>,
    pub effects: Option<usize>,
    pub ready: bool,
    pub message: String,
}

pub fn diagnose(pid: u32, data_root: Option<&Path>) -> Result<RuntimeDiagnostic> {
    let process = Process::attach_ae(pid, false)?;
    let version = file_version(process.image());
    let modules = process.modules()?;
    let flt = modules
        .iter()
        .find(|module| module.name.eq_ignore_ascii_case("flt.dll"));
    let tdb = modules
        .iter()
        .find(|module| module.name.eq_ignore_ascii_case("tdb.dll"));
    let digest = flt.and_then(|module| digest_file(&module.path).ok());
    let mut diagnostic = RuntimeDiagnostic {
        pid,
        image: process.image().to_string_lossy().into_owned(),
        version: version.clone(),
        flt_present: flt.is_some(),
        tdb_present: tdb.is_some(),
        flt_sha256: digest.clone(),
        profile_version: None,
        profile_encoding: None,
        effects: None,
        ready: false,
        message: String::new(),
    };
    if flt.is_none() {
        diagnostic.message = "AE 尚未加载效果模块 FLT.dll，请等待启动完成".into();
        return Ok(diagnostic);
    }
    let Some(version) = version else {
        diagnostic.message = "无法读取 AE 文件版本".into();
        return Ok(diagnostic);
    };
    let profile = match get_profile(&version, digest.as_deref(), data_root) {
        Ok(profile) => profile,
        Err(error) => {
            diagnostic.message = error.to_string();
            return Ok(diagnostic);
        }
    };
    diagnostic.profile_version = Some(profile.version.clone());
    diagnostic.profile_encoding = Some(profile.encoding.clone());
    match Registry::open(&process, data_root) {
        Ok(registry) => match registry.records() {
            Ok(snapshot) => {
                diagnostic.effects = Some(snapshot.records.len());
                diagnostic.ready = true;
                diagnostic.message = format!(
                    "Rust 引擎底座就绪：FLT 目录可读，{} 个效果，{} 个内部名不可读",
                    snapshot.records.len(),
                    snapshot.unnamed.len()
                );
            }
            Err(error) => {
                diagnostic.message = error.to_string();
            }
        },
        Err(error) => {
            diagnostic.message = error.to_string();
        }
    }
    Ok(diagnostic)
}
