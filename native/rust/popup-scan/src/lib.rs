//! Read-only scanner for AE `TDB_DynamicEnglishDisplayName` popup records.
//!
//! This crate is an E3.7a verification tool. It mirrors the Python
//! `PopupSession.scan()` ownership, vtable, page and definition checks but
//! never opens AE for writing, never patches code, and never installs hooks.
//! It is deliberately separate from the production language session.
//!
//! E3.7d moves match-pool, parade, root and `popup_ownership` row discovery
//! into the reusable [`Catalog`] API. The one-shot [`scan`] CLI remains the
//! verification wrapper and keeps its original output shape.

#![cfg(windows)]

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Instant,
};

use aelocalizer_guard_profile::{
    adapt::verify_popup_layout, known_version, parade_vtable, popup_profile,
};

use crate::catalog::validate_tdb_layout;
use crate::host::digest_file;
use crate::read::{decode_text, read_cstring, read_guid, read_u64, region_ok};

pub mod catalog;
pub mod discovery;
mod host;
pub mod profile;
mod read;

pub use catalog::{Catalog, ParadeSearchStats, ParameterEntry, ParameterRow};
pub use discovery::{DiscoveryIdentity, DiscoveryOptions, DiscoveryResult, DiscoveryState};
pub use host::{Module, Process, Region};
pub use profile::{AdoptedProfile, Profile, adopted_profile_path, load_adopted_profile};
pub use read::ReadOnlyMemory;

use serde::{Deserialize, Serialize};
use thiserror::Error;

const POPUP_FIELD_OFFSET: u64 = 0x70;
const POPUP_RECORD_MAX_BYTES: usize = 65536;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Profile(#[from] aelocalizer_guard_profile::pe::ProfileError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ScanError>;

pub struct CatalogTarget<'a> {
    pub pid: u32,
    pub creation_time: u64,
    pub image: &'a Path,
}

pub struct ReadOnlyCatalog {
    pub parameters: Vec<ParameterEntry>,
    pub popup_records: Vec<PopupRecord>,
    pub popup_issue: Option<String>,
}

/// Enumerate live parameter rows with the read-only scanner used by the guard.
/// The explicit layout callback resolves an exact FLT/TDB build from the app's
/// existing adapter profiles. The guard's previously verified layouts cover
/// other builds only when their module identity can be established here.
pub fn enumerate_catalog(
    target: CatalogTarget<'_>,
    data_root: &Path,
    exact_layout: impl FnOnce(&str) -> Option<(Profile, u64)>,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<ReadOnlyCatalog> {
    check_cancelled(cancelled)?;
    let process = Process::attach_ae(target.pid)?;
    if process.creation_time() != target.creation_time || process.image() != target.image {
        return Err(ScanError::Message("AE 已重新连接，请重新读取词条".into()));
    }
    let modules = process.modules()?;
    let flt = module(&modules, "flt.dll")?;
    let tdb = module(&modules, "tdb.dll")?;
    for module in [flt, tdb] {
        verify_loaded_module(process.image(), &modules, module)?;
    }
    let flt_sha = digest_file(&flt.path)?;
    let tdb_sha = digest_file(&tdb.path)?;
    let known = known_version("flt", &flt_sha);
    let mut adopted = None;
    let (profile, parade) = if let Some((profile, parade)) = exact_layout(&flt_sha) {
        (profile, parade)
    } else if known == "24.1.0.78" {
        // The production scanner's match-pool discovery was compared with the
        // complete Python parameter rows on this exact FLT/TDB build.
        (
            Profile::load(data_root, &flt_sha)?,
            root_vtable_rva(flt, &flt_sha, None)?,
        )
    } else if known.is_empty() {
        let draw = module(&modules, "afterfxlib.dll")?;
        let draw_sha = digest_file(&draw.path)?;
        let evidence = require_adopted(
            &process,
            &modules,
            data_root,
            [(flt, &flt_sha), (tdb, &tdb_sha), (draw, &draw_sha)],
        )?;
        let parade = root_vtable_rva(flt, &flt_sha, Some(&evidence))?;
        let profile = evidence.layout.clone();
        adopted = Some(evidence);
        (profile, parade)
    } else {
        return Err(ScanError::Message("此 AE 构建未适配原生参数枚举".into()));
    };
    if !profile.enabled || !profile.flt_sha.eq_ignore_ascii_case(&flt_sha) || parade == 0 {
        return Err(ScanError::Message("此 AE 构建未适配原生参数枚举".into()));
    }
    verify_tdb_sha(&profile, &tdb_sha)?;
    validate_tdb_layout(&process, tdb.base, &profile)?;
    let catalog = Catalog::new_validated(
        &process,
        &profile,
        tdb.base,
        &tdb.path,
        flt.base.saturating_add(parade),
        adopted.is_some(),
    )?;
    let (parades, _) = catalog.target_parades_until(&process, cancelled)?;
    let roots = catalog.roots(&parades)?;
    check_cancelled(cancelled)?;
    let parameters = catalog.parameters(&roots)?;
    check_cancelled(cancelled)?;
    let popups = (|| {
        if let Some(adopted) = &adopted {
            verify_adopted_popup(&process, &modules, tdb, adopted)?;
        }
        // An explicit adapter already matched both DLL hashes and its getters.
        // Older exact builds still need the same unique popup vtable check.
        let popup = popup_profile(&flt.path, Some(&flt_sha), known.is_empty())?;
        let popup_vt = flt.base.saturating_add(value_u64(&popup, "vt_rva")?);
        let rows = catalog.popup_ownership_rows(&roots)?;
        collect_popup_records(&process, &rows, popup_vt, &profile.encoding)
    })();
    check_cancelled(cancelled)?;
    let (popup_records, popup_issue) = match popups {
        Ok((records, _, _, _)) => (records, None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    Ok(ReadOnlyCatalog {
        parameters,
        popup_records,
        popup_issue,
    })
}

pub(crate) fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "全量枚举已取消").into());
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupRecord {
    pub effect_match_name: String,
    pub match_name: String,
    pub address: u64,
    pub guid: String,
    pub parent: u64,
    pub pointer: u64,
    pub offset: u64,
    pub raw: String,
    pub original: String,
    pub text: String,
    pub capacity: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanTimings {
    pub profile_us: u128,
    pub match_pool_us: u128,
    pub parade_search_us: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parade_search: Option<ParadeSearchStats>,
    pub root_walk_us: u128,
    pub parameter_walk_us: u128,
    pub named_tree_us: Option<u128>,
    pub popup_record_parse_us: u128,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanDiagnostics {
    pub read_only: bool,
    pub process_writable: bool,
    pub parades: usize,
    pub roots: usize,
    pub rows: usize,
    pub records: usize,
    pub vt_mismatch: usize,
    pub ptr_invalid: usize,
    pub alias_conflicts: usize,
    pub scan_millis: u128,
    pub timings: ScanTimings,
    pub popup_vt_rva: u64,
    pub root_vtable_rva: u64,
    pub match_pool_rva: u64,
    pub match_pool_discovered: bool,
    pub encoding: String,
    pub profile_version: String,
    pub profile_flt_sha: String,
    pub profile_tdb_sha: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub schema: &'static str,
    pub pid: u32,
    pub creation_time: u64,
    pub image: String,
    pub ae_version: String,
    pub afterfxlib_sha256: String,
    pub flt_sha256: String,
    pub tdb_sha256: String,
    pub popup_vt: u64,
    pub root_vtable: u64,
    pub match_pool: u64,
    pub diagnostics: ScanDiagnostics,
    pub records: Vec<PopupRecord>,
    #[serde(skip)]
    pub parade_cache: ParadeCache,
    #[serde(skip)]
    pub reused_parades: bool,
    #[serde(skip)]
    pub visible_roots: usize,
    #[serde(skip)]
    pub conflicting_pointers: HashSet<u64>,
}

/// Process-local search hints. A cached address never bypasses root, owner,
/// alias or byte validation in the scanner and writer.
#[derive(Clone, Debug)]
pub struct ParadeCache {
    identity: DiscoveryIdentity,
    modules: Vec<Module>,
    afterfxlib_sha: String,
    profile: Profile,
    adopted: Option<AdoptedProfile>,
    popup_vt: u64,
    root_vtable: u64,
    parades: HashSet<u64>,
    roots: Vec<u64>,
}

struct ScanHints<'a> {
    cache: &'a ParadeCache,
    discovery: &'a DiscoveryState,
    visible_streams: &'a [u64],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Owner {
    address: u64,
    guid: [u8; 16],
    parent: u64,
    effect: String,
    param: String,
}

pub fn scan(pid: u32, data_root: &Path) -> Result<ScanResult> {
    scan_impl(pid, data_root, true, None).map(|scan| scan.expect("full scan requested"))
}

/// Start scanning a built-in layout while the independently verified agent attaches.
/// An adapted build must wait until the agent has verified and adopted its profile.
pub fn scan_builtin(pid: u32, data_root: &Path) -> Result<ScanResult> {
    scan_impl(pid, data_root, false, None).map(|scan| scan.expect("full scan requested"))
}

pub fn scan_cached(
    pid: u32,
    data_root: &Path,
    cache: &ParadeCache,
    discovery: &DiscoveryState,
    visible_streams: &[u64],
) -> Result<Option<ScanResult>> {
    scan_impl(
        pid,
        data_root,
        true,
        Some(ScanHints {
            cache,
            discovery,
            visible_streams,
        }),
    )
}

fn scan_impl(
    pid: u32,
    data_root: &Path,
    allow_adopted: bool,
    hints: Option<ScanHints<'_>>,
) -> Result<Option<ScanResult>> {
    let started = Instant::now();
    let process = Process::attach_ae(pid)?;
    let modules = process.modules()?;
    let flt = module(&modules, "flt.dll")?;
    let tdb = module(&modules, "tdb.dll")?;
    let afterfxlib = module(&modules, "afterfxlib.dll")?;
    let flt_sha = digest_file(&flt.path)?;
    if !allow_adopted && known_version("flt", &flt_sha).is_empty() {
        return Err(ScanError::Message(
            "popup scan requires an adopted profile".into(),
        ));
    }
    let tdb_sha = digest_file(&tdb.path)?;
    let afterfxlib_sha = digest_file(&afterfxlib.path)?;
    let adopted = if known_version("flt", &flt_sha).is_empty() {
        Some(require_adopted(
            &process,
            &modules,
            data_root,
            [
                (flt, &flt_sha),
                (tdb, &tdb_sha),
                (afterfxlib, &afterfxlib_sha),
            ],
        )?)
    } else {
        None
    };
    let profile = if let Some(adopted) = &adopted {
        adopted.layout.clone()
    } else {
        Profile::load(data_root, &flt_sha)?
    };
    let version = profile.version.clone();
    verify_tdb_sha(&profile, &tdb_sha)?;
    let (popup_vt_rva, root_vtable_rva) = derive_vtables(
        &process,
        tdb.base,
        &profile,
        || {
            if let Some(adopted) = &adopted {
                verify_adopted_popup(&process, &modules, tdb, adopted)?;
            }
            let popup = popup_profile(&flt.path, Some(&flt_sha), adopted.is_some())?;
            value_u64(&popup, "vt_rva")
        },
        || root_vtable_rva(flt, &flt_sha, adopted.as_ref()),
    )?;
    let popup_vt = flt.base.saturating_add(popup_vt_rva);
    let root_vtable = flt.base.saturating_add(root_vtable_rva);

    let profile_us = started.elapsed().as_micros();
    let stage = Instant::now();
    let catalog = Catalog::new_validated(
        &process,
        &profile,
        tdb.base,
        &tdb.path,
        root_vtable,
        adopted.is_some(),
    )?;
    let match_pool_us = stage.elapsed().as_micros();

    let identity = DiscoveryIdentity::from_process(&process, &profile, catalog.match_pool_rva());
    let mut relevant_modules = vec![flt.clone(), tdb.clone(), afterfxlib.clone()];
    if let Some(adopted) = &adopted
        && !adopted.popup_media_sha.is_empty()
    {
        relevant_modules.push(module(&modules, "mediafoundation.dll")?.clone());
    }
    let mut parade_cache = ParadeCache {
        identity,
        modules: relevant_modules,
        afterfxlib_sha: afterfxlib_sha.clone(),
        profile: profile.clone(),
        adopted,
        popup_vt,
        root_vtable,
        parades: HashSet::new(),
        roots: Vec::new(),
    };
    let mut parade_search_us = 0;
    let mut root_walk_us = 0;
    let mut parade_search = None;
    let mut visible_roots = HashSet::new();
    let reused_parades = if let Some(hints) = &hints
        && parade_cache.same_layout(hints.cache)
    {
        let stage = Instant::now();
        let (mut parades, roots) = catalog.visible_parades(hints.visible_streams)?;
        visible_roots = roots;
        if !hints.visible_streams.is_empty() && visible_roots.is_empty() {
            // Surviving roots from the old panel do not confirm the current one.
            return Ok(None);
        }
        parades.extend(hints.cache.parades.iter().copied());
        let layout = discovery::DiscoveryLayout {
            flt: flt.clone(),
            tdb: tdb.clone(),
            profile: profile.clone(),
            root_vtable,
        };
        if let Some(discovered) = hints.discovery.parades_for(&parade_cache.identity, &layout) {
            parades.extend(discovered.iter().copied());
        }
        parades.retain(|parade| catalog.is_parade(*parade));
        parade_search_us = stage.elapsed().as_micros();
        let stage = Instant::now();
        let reusable = match catalog.roots(&parades) {
            Ok(roots)
                if !roots.is_empty()
                    && (!visible_roots.is_empty()
                        || roots
                            .iter()
                            .any(|root| hints.cache.roots.binary_search(root).is_ok())) =>
            {
                parade_cache.parades = parades;
                parade_cache.roots = roots;
                true
            }
            _ => false,
        };
        root_walk_us = stage.elapsed().as_micros();
        reusable
    } else {
        false
    };
    if !reused_parades {
        if hints.is_some() {
            return Ok(None);
        }
        let stage = Instant::now();
        let (parades, stats) = catalog.target_parades(&process)?;
        parade_cache.parades = parades;
        parade_search = Some(stats);
        parade_search_us += stage.elapsed().as_micros();
        let stage = Instant::now();
        parade_cache.roots = catalog.roots(&parade_cache.parades)?;
        root_walk_us += stage.elapsed().as_micros();
    }
    let stage = Instant::now();
    let (rows, named_tree_us) = catalog.timed_popup_rows(&parade_cache.roots)?;
    let parameter_walk_us = stage.elapsed().as_micros();
    let stage = Instant::now();
    let (mut records, vt_mismatch, ptr_invalid, conflicting_pointers) =
        collect_popup_records(&process, &rows, popup_vt, &profile.encoding)?;
    // Keep the alias prepass over every known owner, then apply visible owners first.
    if !visible_roots.is_empty() {
        records.sort_by_key(|record| !visible_roots.contains(&record.parent));
    }
    let popup_record_parse_us = stage.elapsed().as_micros();

    let scan_millis = started.elapsed().as_millis();
    Ok(Some(ScanResult {
        schema: "aeloc-e37a-rust-popup-scan/1",
        pid: process.pid(),
        creation_time: process.creation_time(),
        image: process.image().display().to_string(),
        ae_version: version,
        afterfxlib_sha256: afterfxlib_sha,
        flt_sha256: flt_sha,
        tdb_sha256: tdb_sha,
        popup_vt,
        root_vtable,
        match_pool: catalog.match_pool_address(),
        diagnostics: ScanDiagnostics {
            read_only: true,
            process_writable: false,
            parades: parade_cache.parades.len(),
            roots: parade_cache.roots.len(),
            rows: rows.len(),
            records: records.len(),
            vt_mismatch,
            ptr_invalid,
            alias_conflicts: conflicting_pointers.len(),
            scan_millis,
            timings: ScanTimings {
                profile_us,
                match_pool_us,
                parade_search_us,
                parade_search,
                root_walk_us,
                parameter_walk_us,
                named_tree_us,
                popup_record_parse_us,
            },
            popup_vt_rva,
            root_vtable_rva,
            match_pool_rva: catalog.match_pool_rva(),
            match_pool_discovered: catalog.match_pool_discovered(),
            encoding: profile.encoding.clone(),
            profile_version: profile.version.clone(),
            profile_flt_sha: profile.flt_sha.clone(),
            profile_tdb_sha: profile.tdb_sha.clone(),
        },
        records,
        parade_cache,
        reused_parades,
        visible_roots: visible_roots.len(),
        conflicting_pointers,
    }))
}

impl ParadeCache {
    fn same_layout(&self, previous: &Self) -> bool {
        self.identity == previous.identity
            && self.modules == previous.modules
            && self.afterfxlib_sha == previous.afterfxlib_sha
            && self.profile == previous.profile
            && self.adopted == previous.adopted
            && self.popup_vt == previous.popup_vt
            && self.root_vtable == previous.root_vtable
    }
}

/// Read-only incremental discovery for the opt-in Rust popup path.
///
/// Opens the target with the same read-only access as [`scan`], validates the
/// profile and TDB layout, and advances the caller-owned discovery state. It
/// never creates a popup writer or calls a write API.
pub fn discover(
    pid: u32,
    data_root: &Path,
    state: &mut DiscoveryState,
    options: &DiscoveryOptions,
) -> Result<DiscoveryResult> {
    let process = Process::attach_ae(pid)?;
    let modules = process.modules()?;
    let flt = module(&modules, "flt.dll")?;
    let tdb = module(&modules, "tdb.dll")?;
    let flt_sha = digest_file(&flt.path)?;
    let tdb_sha = digest_file(&tdb.path)?;
    let adopted = if known_version("flt", &flt_sha).is_empty() {
        let draw = module(&modules, "afterfxlib.dll")?;
        let draw_sha = digest_file(&draw.path)?;
        Some(require_adopted(
            &process,
            &modules,
            data_root,
            [(flt, &flt_sha), (tdb, &tdb_sha), (draw, &draw_sha)],
        )?)
    } else {
        None
    };
    let profile = if let Some(adopted) = &adopted {
        adopted.layout.clone()
    } else {
        Profile::load(data_root, &flt_sha)?
    };
    verify_tdb_sha(&profile, &tdb_sha)?;
    validate_tdb_layout(&process, tdb.base, &profile)?;
    let root_vtable = flt
        .base
        .saturating_add(root_vtable_rva(flt, &flt_sha, adopted.as_ref())?);
    let catalog = Catalog::new_validated(
        &process,
        &profile,
        tdb.base,
        &tdb.path,
        root_vtable,
        adopted.is_some(),
    )?;
    let identity = DiscoveryIdentity::from_process(&process, &profile, catalog.match_pool_rva());
    let layout = discovery::DiscoveryLayout {
        flt: flt.clone(),
        tdb: tdb.clone(),
        profile: profile.clone(),
        root_vtable,
    };
    state.scan_with_layout(&process, &catalog, &identity, layout, options)
}

fn verify_tdb_sha(profile: &Profile, tdb_sha: &str) -> Result<()> {
    if !profile.tdb_sha.eq_ignore_ascii_case(tdb_sha) {
        return Err(ScanError::Message(format!(
            "TDB.dll 构建不匹配：profile={} actual={}",
            profile.tdb_sha, tdb_sha
        )));
    }
    Ok(())
}

fn require_adopted(
    process: &Process,
    loaded_modules: &[Module],
    data_root: &Path,
    identity: [(&Module, &str); 3],
) -> Result<AdoptedProfile> {
    let [(_, flt_sha), (_, tdb_sha), (_, draw_sha)] = identity;
    let adopted = load_adopted_profile(data_root, flt_sha, tdb_sha, draw_sha)?
        .ok_or_else(|| ScanError::Message("当前 AE 模块没有已验证的 Rust 适配".into()))?;
    for (module, _) in identity {
        verify_loaded_module(process.image(), loaded_modules, module)?;
    }
    Ok(adopted)
}

fn verify_loaded_module(ae: &Path, loaded_modules: &[Module], module: &Module) -> Result<()> {
    let same_directory = ae
        .parent()
        .zip(module.path.parent())
        .is_some_and(|(left, right)| {
            left.to_string_lossy()
                .eq_ignore_ascii_case(&right.to_string_lossy())
        });
    let unique = loaded_modules
        .iter()
        .filter(|item| item.name.eq_ignore_ascii_case(&module.name))
        .take(2)
        .count()
        == 1;
    if !same_directory || !unique || module.base == 0 {
        return Err(ScanError::Message(format!(
            "AE 的 {} 模块来源不唯一或不在安装目录",
            module.name
        )));
    }
    Ok(())
}

fn root_vtable_rva(flt: &Module, flt_sha: &str, adopted: Option<&AdoptedProfile>) -> Result<u64> {
    let parade = parade_vtable(&flt.path, Some(flt_sha), adopted.is_some())?;
    let rva = value_u64(&parade, "vt_rva")?;
    if adopted.is_some_and(|adopted| adopted.root_vtable == 0 || adopted.root_vtable != rva) {
        return Err(ScanError::Message(
            "已采用的 Rust 配置与当前 parade vtable 不匹配".into(),
        ));
    }
    Ok(rva)
}

fn verify_adopted_popup(
    process: &Process,
    modules: &[Module],
    tdb: &Module,
    adopted: &AdoptedProfile,
) -> Result<()> {
    if !adopted.popup_layout_verified {
        return Err(ScanError::Message("Rust 适配未验证下拉参数布局".into()));
    }
    let media = if adopted.popup_media_sha.is_empty() {
        None
    } else {
        let media = module(modules, "mediafoundation.dll")?;
        verify_loaded_module(process.image(), modules, media)?;
        Some((media.path.as_path(), adopted.popup_media_sha.as_str()))
    };
    verify_popup_layout(&tdb.path, &adopted.layout.tdb_sha, media)?;
    Ok(())
}

fn module<'a>(modules: &'a [Module], name: &str) -> Result<&'a Module> {
    modules
        .iter()
        .find(|module| module.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| ScanError::Message(format!("AE 尚未加载 {name}")))
}

fn value_u64(value: &serde_json::Value, key: &str) -> Result<u64> {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| ScanError::Message(format!("profile 缺少 {key}")))
}

fn derive_vtables<F, G>(
    memory: &dyn ReadOnlyMemory,
    tdb_base: u64,
    profile: &Profile,
    popup: F,
    parade: G,
) -> Result<(u64, u64)>
where
    F: FnOnce() -> Result<u64>,
    G: FnOnce() -> Result<u64>,
{
    validate_tdb_layout(memory, tdb_base, profile)?;
    Ok((popup()?, parade()?))
}

fn collect_popup_records(
    memory: &dyn ReadOnlyMemory,
    rows: &[ParameterRow],
    popup_vt: u64,
    encoding: &str,
) -> Result<(Vec<PopupRecord>, usize, usize, HashSet<u64>)> {
    let mut pointer_owners: HashMap<u64, HashSet<Owner>> = HashMap::new();
    for row in rows {
        if row.address == 0 {
            continue;
        }
        let owner = Owner {
            address: row.address,
            guid: row.guid,
            parent: row.parent,
            effect: row.effect_match_name.clone(),
            param: row.match_name.clone(),
        };
        if let Ok(pointer) = read_u64(memory, row.address.saturating_add(POPUP_FIELD_OFFSET))
            && pointer != 0
        {
            pointer_owners.entry(pointer).or_default().insert(owner);
        }
    }
    let mut blocked: HashSet<u64> = pointer_owners
        .iter()
        .filter(|(_, owners)| owners.len() > 1)
        .map(|(pointer, _)| *pointer)
        .collect();
    let mut by_pointer: HashMap<u64, PopupRecord> = HashMap::new();
    let mut vt_mismatch = 0usize;
    let mut ptr_invalid = 0usize;

    for row in rows {
        if row.effect_match_name.is_empty() || row.match_name.is_empty() {
            continue;
        }
        if read_guid(memory, row.address.saturating_add(8)).ok() != Some(row.guid) {
            continue;
        }
        if read_u64(memory, row.address.saturating_add(32)).ok() != Some(row.parent) {
            continue;
        }
        if read_u64(memory, row.address).ok() != Some(popup_vt) {
            vt_mismatch += 1;
            continue;
        }
        let pointer = match read_u64(memory, row.address.saturating_add(POPUP_FIELD_OFFSET)) {
            Ok(pointer) if pointer != 0 => pointer,
            _ => continue,
        };
        if blocked.contains(&pointer) {
            continue;
        }
        if !region_ok(memory, pointer) {
            ptr_invalid += 1;
            continue;
        }
        let Some(raw) = read_cstring(memory, pointer, POPUP_RECORD_MAX_BYTES)? else {
            continue;
        };
        if raw.is_empty() || !raw.contains(&b'|') {
            continue;
        }
        let text = decode_text(&raw, encoding);
        let guid = hex::encode(row.guid);
        let record = PopupRecord {
            effect_match_name: row.effect_match_name.clone(),
            match_name: row.match_name.clone(),
            address: row.address,
            guid: guid.clone(),
            parent: row.parent,
            pointer,
            offset: POPUP_FIELD_OFFSET,
            raw: hex::encode(&raw),
            original: hex::encode(&raw),
            text,
            capacity: raw.len() as u64 + 1,
        };
        if let Some(old) = by_pointer.get(&pointer)
            && (old.address != record.address
                || old.guid != record.guid
                || old.parent != record.parent
                || old.effect_match_name != record.effect_match_name
                || old.match_name != record.match_name)
        {
            blocked.insert(pointer);
            by_pointer.remove(&pointer);
            continue;
        }
        by_pointer.insert(pointer, record);
    }
    for pointer in &blocked {
        by_pointer.remove(pointer);
    }
    let mut records: Vec<PopupRecord> = by_pointer.into_values().collect();
    records.sort_by(|left, right| {
        (
            left.address,
            left.pointer,
            left.guid.as_str(),
            left.effect_match_name.as_str(),
            left.match_name.as_str(),
        )
            .cmp(&(
                right.address,
                right.pointer,
                right.guid.as_str(),
                right.effect_match_name.as_str(),
                right.match_name.as_str(),
            ))
    });
    Ok((records, vt_mismatch, ptr_invalid, blocked))
}

/// Compare two record sets by the fields required for E3.7a.
pub fn compare_records(python: &[PopupRecord], rust: &[PopupRecord]) -> RecordComparison {
    let mut p = python.to_vec();
    let mut r = rust.to_vec();
    let key = |record: &PopupRecord| {
        (
            record.address,
            record.guid.clone(),
            record.parent,
            record.pointer,
            record.effect_match_name.clone(),
            record.match_name.clone(),
        )
    };
    p.sort_by_key(key);
    r.sort_by_key(key);
    let mut matched = 0usize;
    let mut mismatched = Vec::new();
    let by_key: HashMap<_, _> = p.iter().map(|record| (key(record), record)).collect();
    for record in &r {
        match by_key.get(&key(record)) {
            Some(expected)
                if expected.raw == record.raw
                    && expected.original == record.original
                    && expected.capacity == record.capacity
                    && expected.offset == record.offset =>
            {
                matched += 1;
            }
            Some(expected) => mismatched.push(ComparisonMismatch {
                key: format!(
                    "{:X}/{}@{}",
                    record.address, record.effect_match_name, record.match_name
                ),
                expected: (*expected).clone(),
                actual: record.clone(),
            }),
            None => mismatched.push(ComparisonMismatch {
                key: format!(
                    "{:X}/{}@{}",
                    record.address, record.effect_match_name, record.match_name
                ),
                expected: PopupRecord {
                    effect_match_name: String::new(),
                    match_name: String::new(),
                    address: 0,
                    guid: String::new(),
                    parent: 0,
                    pointer: 0,
                    offset: 0,
                    raw: String::new(),
                    original: String::new(),
                    text: String::new(),
                    capacity: 0,
                },
                actual: record.clone(),
            }),
        }
    }
    let rust_keys: HashSet<_> = r.iter().map(key).collect();
    let missing_in_rust: Vec<PopupRecord> = p
        .into_iter()
        .filter(|record| !rust_keys.contains(&key(record)))
        .collect();
    RecordComparison {
        python_records: python.len(),
        rust_records: rust.len(),
        matched,
        only_in_python: missing_in_rust,
        mismatched,
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordComparison {
    pub python_records: usize,
    pub rust_records: usize,
    pub matched: usize,
    pub only_in_python: Vec<PopupRecord>,
    pub mismatched: Vec<ComparisonMismatch>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonMismatch {
    pub key: String,
    pub expected: PopupRecord,
    pub actual: PopupRecord,
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io};

    use super::*;

    const RECORD_BASE: u64 = 0x2000_0000;
    const RECORD_SIZE: usize = 0x4000;

    #[test]
    fn adopted_modules_must_come_from_one_loaded_image_in_the_ae_directory() {
        let ae = Path::new(r"E:\Adobe\AfterFX.exe");
        let flt = Module {
            base: 0x1000,
            name: "FLT.dll".into(),
            path: r"E:\ADOBE\FLT.dll".into(),
        };
        assert!(verify_loaded_module(ae, std::slice::from_ref(&flt), &flt).is_ok());
        let other = Module {
            name: "flt.DLL".into(),
            path: r"E:\Other\flt.dll".into(),
            ..flt.clone()
        };
        assert!(verify_loaded_module(ae, std::slice::from_ref(&other), &other).is_err());
        assert!(verify_loaded_module(ae, &[flt.clone(), other], &flt).is_err());
    }

    struct ZeroMemory;

    struct RecordMemory {
        bytes: BTreeMap<u64, u8>,
    }

    impl RecordMemory {
        fn new() -> Self {
            Self {
                bytes: BTreeMap::new(),
            }
        }

        fn write(&mut self, address: u64, data: &[u8]) {
            for (offset, byte) in data.iter().enumerate() {
                self.bytes.insert(address + offset as u64, *byte);
            }
        }

        fn write_u64(&mut self, address: u64, value: u64) {
            self.write(address, &value.to_le_bytes());
        }
    }

    fn record_region() -> Region {
        Region {
            base: RECORD_BASE,
            size: RECORD_SIZE,
            state: 0x1000,
            protect: 0x04,
            kind: 0x20000,
        }
    }

    impl ReadOnlyMemory for RecordMemory {
        fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>> {
            let end = address.saturating_add(size as u64);
            if address < RECORD_BASE || end > RECORD_BASE + RECORD_SIZE as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "read outside region",
                ));
            }
            let mut out = vec![0u8; size];
            for (offset, byte) in out.iter_mut().enumerate() {
                if let Some(value) = self.bytes.get(&(address + offset as u64)) {
                    *byte = *value;
                }
            }
            Ok(out)
        }

        fn region_at(&self, address: u64) -> Option<Region> {
            (address >= RECORD_BASE && address < RECORD_BASE + RECORD_SIZE as u64)
                .then_some(record_region())
        }

        fn regions(&self) -> Vec<Region> {
            vec![record_region()]
        }
    }

    fn write_row(
        memory: &mut RecordMemory,
        address: u64,
        guid: [u8; 16],
        parent: u64,
        pointer: u64,
        popup_vt: u64,
    ) {
        memory.write_u64(address, popup_vt);
        memory.write(address + 8, &guid);
        memory.write_u64(address + 32, parent);
        memory.write_u64(address + POPUP_FIELD_OFFSET, pointer);
    }

    fn row(address: u64, guid: [u8; 16], parent: u64, effect: &str, param: &str) -> ParameterRow {
        ParameterRow {
            effect_match_name: effect.into(),
            match_name: param.into(),
            address,
            guid,
            parent,
        }
    }

    impl ReadOnlyMemory for ZeroMemory {
        fn read(&self, _address: u64, size: usize) -> io::Result<Vec<u8>> {
            Ok(vec![0u8; size])
        }

        fn region_at(&self, _address: u64) -> Option<Region> {
            Some(Region {
                base: 0x1000_0000,
                size: 0x1000,
                state: 0x1000,
                protect: 0x04,
                kind: 0x20000,
            })
        }

        fn regions(&self) -> Vec<Region> {
            Vec::new()
        }
    }

    fn profile() -> Profile {
        Profile {
            version: "test".into(),
            flt_sha: "flt-test".into(),
            tdb_sha: "tdb-test".into(),
            group_vector: 0x300,
            named_vector: false,
            named_map: 0x320,
            named_tree: false,
            display_cache: 0xE0,
            fc_vtable: 0,
            manager: 0,
            registry_vector: 0,
            name_get: 0,
            match_get: 0,
            category_get: 0,
            match_encoding: String::new(),
            match_pool: 0x400,
            parent_get: 0x10,
            stream_match_get: 0x20,
            count_get: 0x30,
            count_bytes: vec![0x8B, 0x81, 0xD0, 0x02, 0x00, 0x00, 0xC3],
            encoding: "utf8".into(),
            enabled: true,
        }
    }

    #[test]
    fn scan_preflight_keeps_tdb_errors_before_profile_derivation() {
        let popup_called = std::cell::Cell::new(false);
        let parade_called = std::cell::Cell::new(false);
        let error = derive_vtables(
            &ZeroMemory,
            0x1000_0000,
            &profile(),
            || {
                popup_called.set(true);
                Ok(1u64)
            },
            || {
                parade_called.set(true);
                Ok(2u64)
            },
        )
        .expect_err("invalid TDB layout must fail closed");
        assert!(error.to_string().contains("TDB parent getter"));
        assert!(!popup_called.get());
        assert!(!parade_called.get());
    }

    #[test]
    fn popup_records_block_shared_pointer_alias_before_records() {
        let mut memory = RecordMemory::new();
        let popup_vt = RECORD_BASE + 0x400;
        let parent = RECORD_BASE + 0x300;
        let pointer = RECORD_BASE + 0x2000;
        let named = RECORD_BASE + 0x100;
        let unnamed = RECORD_BASE + 0x200;
        memory.write(pointer, b"A|B\0");
        write_row(&mut memory, named, [0x11; 16], parent, pointer, popup_vt);
        write_row(&mut memory, unnamed, [0x22; 16], parent, pointer, popup_vt);
        let rows = [
            row(named, [0x11; 16], parent, "Effect", "Param"),
            row(unnamed, [0x22; 16], parent, "", ""),
        ];

        let (records, vt_mismatch, ptr_invalid, alias_conflicts) =
            collect_popup_records(&memory, &rows, popup_vt, "utf8").expect("records");

        assert!(records.is_empty(), "{records:?}");
        assert_eq!(vt_mismatch, 0);
        assert_eq!(ptr_invalid, 0);
        assert_eq!(alias_conflicts.len(), 1);
    }

    #[test]
    fn popup_records_reject_pointer_outside_private_region() {
        let mut memory = RecordMemory::new();
        let popup_vt = RECORD_BASE + 0x400;
        let parent = RECORD_BASE + 0x300;
        let address = RECORD_BASE + 0x100;
        write_row(
            &mut memory,
            address,
            [0x11; 16],
            parent,
            0xDEAD_0000,
            popup_vt,
        );
        let rows = [row(address, [0x11; 16], parent, "Effect", "Param")];

        let (records, vt_mismatch, ptr_invalid, alias_conflicts) =
            collect_popup_records(&memory, &rows, popup_vt, "utf8").expect("records");

        assert!(records.is_empty());
        assert_eq!(vt_mismatch, 0);
        assert_eq!(ptr_invalid, 1);
        assert!(alias_conflicts.is_empty());
    }
}
