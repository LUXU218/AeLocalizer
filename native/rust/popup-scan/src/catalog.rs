//! Reusable, read-only parameter discovery for popup records.
//!
//! `Catalog` owns the verified profile dependency and exposes match-pool,
//! parade, root and `popup_ownership` rows without exposing any write path.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
    sync::mpsc::sync_channel,
    thread,
    time::Instant,
};

use serde::Serialize;

use crate::{
    Result, ScanError,
    host::Process,
    profile::Profile,
    read::{
        BLOCK, MAX_STREAMS, MEM_COMMIT, MEM_PRIVATE, PAGE_GUARD, PARADE_SCAN_OVERLAP,
        ReadOnlyMemory, bounded_ascii, decode_text, parade_parents, read_bytes, read_guid,
        read_u64,
    },
};

const PARADE_NAME: &str = "ADBE Effect Parade";
const MAX_PARAMETER_LABEL: usize = 4096;
const DISPLAY_CACHE_SIZE: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterRow {
    pub effect_match_name: String,
    pub match_name: String,
    pub address: u64,
    pub guid: [u8; 16],
    pub parent: u64,
}

/// A complete read-only parameter row. `popup` records only need the
/// ownership subset above; the localization engine also needs the PF label,
/// display-name cache and effect/parameter path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterEntry {
    pub effect_match_name: String,
    pub match_name: String,
    pub display_name: String,
    pub pf_name: String,
    pub address: u64,
    pub guid: [u8; 16],
    pub parent: u64,
    pub path: Vec<String>,
    pub display_cache_ok: bool,
}

pub struct Catalog<'a> {
    memory: &'a dyn ReadOnlyMemory,
    profile: &'a Profile,
    tdb_base: u64,
    root_vtable: u64,
    names: HashMap<Vec<u8>, String>,
    match_pool_rva: u64,
    match_pool_discovered: bool,
    adopted: bool,
}

impl fmt::Debug for Catalog<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Catalog")
            .field("tdb_base", &self.tdb_base)
            .field("root_vtable", &self.root_vtable)
            .field("match_pool_rva", &self.match_pool_rva)
            .field("match_pool_discovered", &self.match_pool_discovered)
            .field("names", &self.names.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Catalog<'a> {
    pub fn new(
        memory: &'a dyn ReadOnlyMemory,
        profile: &'a Profile,
        tdb_base: u64,
        tdb_path: &Path,
        root_vtable: u64,
    ) -> Result<Self> {
        validate_tdb_layout(memory, tdb_base, profile)?;
        Self::new_validated(memory, profile, tdb_base, tdb_path, root_vtable, false)
    }

    /// Construct after the caller has validated the TDB layout.
    pub(crate) fn new_validated(
        memory: &'a dyn ReadOnlyMemory,
        profile: &'a Profile,
        tdb_base: u64,
        tdb_path: &Path,
        root_vtable: u64,
        adopted: bool,
    ) -> Result<Self> {
        let (match_pool_rva, match_pool_discovered) = if profile.match_pool != 0 {
            (profile.match_pool, false)
        } else {
            (discover_match_pool(memory, tdb_base, tdb_path)?, true)
        };
        let names = read_match_pool(memory, tdb_base.saturating_add(match_pool_rva))?;
        Ok(Self {
            memory,
            profile,
            tdb_base,
            root_vtable,
            names,
            match_pool_rva,
            match_pool_discovered,
            adopted,
        })
    }

    pub fn names(&self) -> &HashMap<Vec<u8>, String> {
        &self.names
    }

    pub fn match_pool_rva(&self) -> u64 {
        self.match_pool_rva
    }

    pub fn match_pool_address(&self) -> u64 {
        self.tdb_base.saturating_add(self.match_pool_rva)
    }

    pub fn match_pool_discovered(&self) -> bool {
        self.match_pool_discovered
    }

    pub fn parades(&self) -> Result<HashSet<u64>> {
        let (blocks, mut stats) = parade_blocks(self.memory);
        scan_parade_blocks(self.memory, self, &blocks, &mut stats, &|| false)
    }

    pub(crate) fn target_parades(
        &self,
        process: &Process,
    ) -> Result<(HashSet<u64>, ParadeSearchStats)> {
        self.target_parades_until(process, &|| false)
    }

    pub(crate) fn target_parades_until(
        &self,
        process: &Process,
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<(HashSet<u64>, ParadeSearchStats)> {
        let (blocks, mut stats) = parade_blocks(process);
        let serial = std::env::var_os("AELOC_POPUP_SCAN_WORKERS").is_some_and(|value| value == "1");
        let parades = if !serial && blocks.len() > 1 {
            scan_parade_blocks_concurrently(process, self, &blocks, &mut stats, cancelled)?
        } else {
            scan_parade_blocks(process, self, &blocks, &mut stats, cancelled)?
        };
        Ok((parades, stats))
    }

    pub fn roots(&self, parades: &HashSet<u64>) -> Result<Vec<u64>> {
        collect_roots(
            self.memory,
            self.profile,
            &self.names,
            parades,
            self.root_vtable,
        )
    }

    /// Return every linked owner needed by the popup alias prepass.
    pub fn popup_rows(&self, roots: &[u64]) -> Result<Vec<ParameterRow>> {
        Ok(self.timed_popup_rows(roots)?.0)
    }

    pub(crate) fn timed_popup_rows(
        &self,
        roots: &[u64],
    ) -> Result<(Vec<ParameterRow>, Option<u128>)> {
        collect_rows(self.memory, self.profile, &self.names, roots, self.adopted)
    }

    /// Return complete parameter rows used by the localization engine.
    ///
    /// The display-name cache is read best-effort, matching Python
    /// `ParameterCatalog.rows`: a malformed cache falls back to the PF label
    /// for that row instead of aborting the whole catalog.
    pub fn parameters(&self, roots: &[u64]) -> Result<Vec<ParameterEntry>> {
        collect_parameters(self.memory, self.profile, &self.names, roots, self.adopted)
    }

    /// Explicit name for the Python `rows(popup_ownership=True)` subset.
    pub fn popup_ownership_rows(&self, roots: &[u64]) -> Result<Vec<ParameterRow>> {
        self.popup_rows(roots)
    }

    pub fn root_vtable(&self) -> u64 {
        self.root_vtable
    }

    pub fn is_parade(&self, address: u64) -> bool {
        read_guid(self.memory, address.saturating_add(8))
            .ok()
            .and_then(|guid| self.names.get(guid.as_slice()))
            .is_some_and(|name| name == PARADE_NAME)
    }

    /// Resolve visible activity streams to their owning parade/root pairs.
    ///
    /// Streams are hints only: an address is accepted only after the parade
    /// GUID, root vtable/parent and parade vector checks pass.
    pub fn visible_parades(&self, streams: &[u64]) -> Result<(HashSet<u64>, HashSet<u64>)> {
        let mut parades = HashSet::new();
        let mut roots = HashSet::new();
        for stream in streams.iter().take(128) {
            if *stream == 0 || *stream % 8 != 0 {
                continue;
            }
            let Ok(root) = read_u64(self.memory, stream.saturating_add(32)) else {
                continue;
            };
            if root == 0 || root % 8 != 0 {
                continue;
            }
            let Ok(parade) = read_u64(self.memory, root.saturating_add(32)) else {
                continue;
            };
            if read_u64(self.memory, root).ok() != Some(self.root_vtable)
                || !self.is_parade(parade)
                || !self.parade_contains_root(parade, root)
            {
                continue;
            }
            parades.insert(parade);
            roots.insert(root);
        }
        Ok((parades, roots))
    }

    fn parade_contains_root(&self, parade: u64, root: u64) -> bool {
        let Ok(vector) = read_bytes(
            self.memory,
            parade.saturating_add(self.profile.group_vector),
            16,
        ) else {
            return false;
        };
        let begin = u64::from_le_bytes(vector[0..8].try_into().expect("8 bytes"));
        let end = u64::from_le_bytes(vector[8..16].try_into().expect("8 bytes"));
        if end < begin || (end - begin) % 8 != 0 || end - begin > (MAX_STREAMS as u64) * 8 {
            return false;
        }
        let Ok(data) = read_bytes(self.memory, begin, (end - begin) as usize) else {
            return false;
        };
        data.as_chunks::<8>()
            .0
            .iter()
            .any(|chunk| u64::from_le_bytes(*chunk) == root)
    }
}

pub(crate) fn validate_tdb_layout(
    memory: &dyn ReadOnlyMemory,
    tdb_base: u64,
    profile: &Profile,
) -> Result<()> {
    if profile.parent_get == 0 || profile.stream_match_get == 0 || profile.count_get == 0 {
        return Err(ScanError::Message("TDB 参数结构布局缺失".into()));
    }
    let parent = read_bytes(memory, tdb_base.saturating_add(profile.parent_get), 5)?;
    if parent != [0x48, 0x8B, 0x41, 0x20, 0xC3] {
        return Err(ScanError::Message("TDB parent getter 不匹配".into()));
    }
    let stream = read_bytes(memory, tdb_base.saturating_add(profile.stream_match_get), 5)?;
    if stream != [0x48, 0x8D, 0x41, 0x08, 0xC3] {
        return Err(ScanError::Message("TDB stream getter 不匹配".into()));
    }
    if profile.count_bytes.is_empty() {
        return Err(ScanError::Message("TDB count bytes 缺失".into()));
    }
    let count = read_bytes(
        memory,
        tdb_base.saturating_add(profile.count_get),
        profile.count_bytes.len(),
    )?;
    if count != profile.count_bytes {
        return Err(ScanError::Message("TDB count getter 不匹配".into()));
    }
    Ok(())
}

fn writable_sections(path: &Path) -> Result<Vec<(u64, u64)>> {
    let raw = std::fs::read(path)?;
    let e_lfanew = u32_at(&raw, 0x3C)? as usize;
    let coff = e_lfanew
        .checked_add(4)
        .ok_or_else(|| ScanError::Message("PE header 越界".into()))?;
    let nsect = u16_at(&raw, coff + 2)? as usize;
    let optsz = u16_at(&raw, coff + 16)? as usize;
    let section = coff
        .checked_add(20)
        .and_then(|base| base.checked_add(optsz))
        .ok_or_else(|| ScanError::Message("PE section 越界".into()))?;
    let mut out = Vec::new();
    for index in 0..nsect {
        let at = section + index * 40;
        let vsize = u32_at(&raw, at + 8)? as u64;
        let vaddr = u32_at(&raw, at + 12)? as u64;
        let rawsz = u32_at(&raw, at + 16)? as u64;
        let chars = u32_at(&raw, at + 36)?;
        if chars & 0x8000_0000 != 0 && chars & 0x2000_0000 == 0 {
            out.push((vaddr, vsize.max(rawsz)));
        }
    }
    Ok(out)
}

fn u16_at(raw: &[u8], at: usize) -> Result<u16> {
    let bytes = raw
        .get(at..at + 2)
        .ok_or_else(|| ScanError::Message("PE u16 越界".into()))?;
    Ok(u16::from_le_bytes(bytes.try_into().expect("2 bytes")))
}

fn u32_at(raw: &[u8], at: usize) -> Result<u32> {
    let bytes = raw
        .get(at..at + 4)
        .ok_or_else(|| ScanError::Message("PE u32 越界".into()))?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
}

fn candidate_names(
    memory: &dyn ReadOnlyMemory,
    buckets: u64,
    count: u64,
    limit: usize,
) -> Result<Vec<String>> {
    let heads = read_bytes(
        memory,
        buckets,
        (count as usize)
            .checked_mul(8)
            .ok_or_else(|| ScanError::Message("match-pool bucket 过大".into()))?,
    )?;
    let mut names = Vec::new();
    for chunk in heads.as_chunks::<8>().0 {
        let bucket = u64::from_le_bytes(*chunk);
        if bucket == 0 {
            continue;
        }
        let node = read_u64(memory, bucket)?;
        if node == 0 {
            continue;
        }
        let data = read_bytes(memory, node, 80)?;
        let pointer = u64::from_le_bytes(data[16..24].try_into().expect("8 bytes"));
        let pointer = if pointer == 0 { node + 24 } else { pointer };
        let name = bounded_ascii(memory, pointer, 256)?;
        if name.is_empty() {
            continue;
        }
        names.push(name);
        if names.len() >= limit {
            break;
        }
    }
    Ok(names)
}

fn pool_has_parade(memory: &dyn ReadOnlyMemory, buckets: u64, count: u64) -> Result<bool> {
    let heads = read_bytes(
        memory,
        buckets,
        (count as usize)
            .checked_mul(8)
            .ok_or_else(|| ScanError::Message("match-pool bucket 过大".into()))?,
    )?;
    let mut seen = HashSet::new();
    for chunk in heads.as_chunks::<8>().0 {
        let bucket = u64::from_le_bytes(*chunk);
        if bucket == 0 {
            continue;
        }
        let mut node = read_u64(memory, bucket)?;
        while node != 0 && seen.insert(node) {
            if seen.len() > 200_000 {
                return Err(ScanError::Message("match-pool 节点过多".into()));
            }
            let data = read_bytes(memory, node, 80)?;
            let pointer = u64::from_le_bytes(data[16..24].try_into().expect("8 bytes"));
            let pointer = if pointer == 0 { node + 24 } else { pointer };
            if let Ok(name) = bounded_ascii(memory, pointer, 256)
                && name == PARADE_NAME
            {
                return Ok(true);
            }
            node = u64::from_le_bytes(data[0..8].try_into().expect("8 bytes"));
        }
    }
    Ok(false)
}

fn discover_match_pool(memory: &dyn ReadOnlyMemory, tdb_base: u64, tdb_path: &Path) -> Result<u64> {
    let mut candidates: HashMap<u64, u64> = HashMap::new();
    for (vaddr, size) in writable_sections(tdb_path)? {
        let bytes = match memory.read(tdb_base.saturating_add(vaddr), size as usize) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        if bytes.len() < 48 {
            continue;
        }
        for at in (0..=bytes.len() - 48).step_by(8) {
            let count = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().expect("8 bytes"));
            let buckets = u64::from_le_bytes(bytes[at + 40..at + 48].try_into().expect("8 bytes"));
            if !(16..=65536).contains(&count) || count & (count - 1) != 0 {
                continue;
            }
            if buckets < 0x10000 {
                continue;
            }
            let Ok(names) = candidate_names(memory, buckets, count, 32) else {
                continue;
            };
            if names.len() < 6 || !names.iter().any(|name| name.starts_with("ADBE ")) {
                continue;
            }
            match pool_has_parade(memory, buckets, count) {
                Ok(true) => {
                    candidates.insert(vaddr.saturating_add(at as u64), count);
                }
                Ok(false) => {}
                Err(_) => continue,
            }
        }
    }
    match candidates.len() {
        0 => Err(ScanError::Message("未找到 TDB match-pool".into())),
        1 => Ok(*candidates.keys().next().expect("one candidate")),
        count => Err(ScanError::Message(format!(
            "match-pool 候选不唯一（{count}）"
        ))),
    }
}

fn read_match_pool(memory: &dyn ReadOnlyMemory, pool: u64) -> Result<HashMap<Vec<u8>, String>> {
    let count = read_u64(memory, pool.saturating_add(8))?;
    if !(1..=1_048_576).contains(&count) || count & (count - 1) != 0 {
        return Err(ScanError::Message("match-pool 结构不匹配".into()));
    }
    let buckets = read_u64(memory, pool.saturating_add(40))?;
    let heads = read_bytes(
        memory,
        buckets,
        (count as usize)
            .checked_mul(8)
            .ok_or_else(|| ScanError::Message("match-pool bucket 过大".into()))?,
    )?;
    let mut seen = HashSet::new();
    let mut names = HashMap::new();
    for chunk in heads.as_chunks::<8>().0 {
        let bucket = u64::from_le_bytes(*chunk);
        let mut node = if bucket == 0 {
            0
        } else {
            match read_u64(memory, bucket) {
                Ok(node) => node,
                Err(_) => continue,
            }
        };
        while node != 0 && seen.insert(node) {
            if seen.len() > 200_000 {
                return Err(ScanError::Message("match-pool 节点过多".into()));
            }
            let data = match read_bytes(memory, node, 80) {
                Ok(data) => data,
                Err(_) => break,
            };
            let pointer = u64::from_le_bytes(data[16..24].try_into().expect("8 bytes"));
            let pointer = if pointer == 0 { node + 24 } else { pointer };
            if let Ok(name) = bounded_ascii(memory, pointer, 256) {
                names.insert(data[64..80].to_vec(), name);
            }
            node = u64::from_le_bytes(data[0..8].try_into().expect("8 bytes"));
        }
    }
    Ok(names)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ParadeSearchStats {
    workers: usize,
    region_enumeration_us: u128,
    blocks: usize,
    failed_reads: usize,
    requested_bytes: u64,
    // Work on two scan lanes overlaps. These two durations are summed across lanes.
    read_work_us: u128,
    match_work_us: u128,
    verify_parents_us: u128,
}

type Block = (u64, usize);

fn parade_blocks(memory: &dyn ReadOnlyMemory) -> (Vec<Block>, ParadeSearchStats) {
    let started = Instant::now();
    let regions = memory.regions();
    let mut stats = ParadeSearchStats {
        workers: 1,
        region_enumeration_us: started.elapsed().as_micros(),
        ..ParadeSearchStats::default()
    };
    let mut blocks = Vec::new();
    for region in regions {
        if region.state != MEM_COMMIT
            || region.kind != MEM_PRIVATE
            || region.protect & PAGE_GUARD != 0
            || !matches!(region.protect & 0xFF, 0x04 | 0x08)
        {
            continue;
        }
        let mut at = region.base;
        let end = region.end();
        while at < end {
            let size = (BLOCK + PARADE_SCAN_OVERLAP).min((end - at) as usize);
            stats.requested_bytes += size as u64;
            blocks.push((at, size));
            at = at.saturating_add(BLOCK as u64);
        }
    }
    stats.blocks = blocks.len();
    (blocks, stats)
}

#[derive(Default)]
struct BlockReader {
    data: Vec<u8>,
    failed_reads: usize,
    read_us: u128,
    match_us: u128,
}

impl BlockReader {
    fn parents(
        &mut self,
        memory: &dyn ReadOnlyMemory,
        (address, size): Block,
        pattern: [u8; 8],
    ) -> Vec<u64> {
        if self.data.len() < size {
            self.data.resize(size, 0);
        }
        let chunk = &mut self.data[..size];
        let stage = Instant::now();
        let read = memory.read_into(address, chunk);
        self.read_us += stage.elapsed().as_micros();
        if read.is_err() {
            self.failed_reads += 1;
            return Vec::new();
        }
        let stage = Instant::now();
        let parents = parade_parents(address, chunk, pattern)
            .filter(|parent| *parent != 0)
            .collect();
        self.match_us += stage.elapsed().as_micros();
        parents
    }

    fn account(&self, stats: &mut ParadeSearchStats) {
        stats.failed_reads += self.failed_reads;
        stats.read_work_us += self.read_us;
        stats.match_work_us += self.match_us;
    }
}

fn verify_parents(catalog: &Catalog, parents: Vec<u64>, parades: &mut HashSet<u64>) {
    for parent in parents {
        // Cache successful owners only. A transient parent read failure gets
        // another chance when a later root points to the same parade.
        if !parades.contains(&parent) && catalog.is_parade(parent) {
            parades.insert(parent);
        }
    }
}

fn scan_parade_blocks(
    memory: &dyn ReadOnlyMemory,
    catalog: &Catalog,
    blocks: &[Block],
    stats: &mut ParadeSearchStats,
    cancelled: &impl Fn() -> bool,
) -> Result<HashSet<u64>> {
    let pattern = catalog.root_vtable().to_le_bytes();
    let mut reader = BlockReader::default();
    let mut parades = HashSet::new();
    for &block in blocks {
        crate::check_cancelled(cancelled)?;
        let parents = reader.parents(memory, block, pattern);
        let stage = Instant::now();
        verify_parents(catalog, parents, &mut parades);
        stats.verify_parents_us += stage.elapsed().as_micros();
    }
    reader.account(stats);
    Ok(parades)
}

fn scan_parade_blocks_concurrently(
    memory: &(impl ReadOnlyMemory + Sync),
    catalog: &Catalog,
    blocks: &[Block],
    stats: &mut ParadeSearchStats,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<HashSet<u64>> {
    let pattern = catalog.root_vtable().to_le_bytes();
    thread::scope(|scope| {
        let (send, receive) = sync_channel(1);
        let worker = thread::Builder::new()
            .name("popup-parade-scan".to_owned())
            .spawn_scoped(scope, move || {
                let mut reader = BlockReader::default();
                for &block in blocks.iter().skip(1).step_by(2) {
                    if cancelled() || send.send(reader.parents(memory, block, pattern)).is_err() {
                        break;
                    }
                }
                reader
            });
        let Ok(worker) = worker else {
            return scan_parade_blocks(memory, catalog, blocks, stats, cancelled);
        };
        stats.workers = 2;
        let mut reader = BlockReader::default();
        let mut parades = HashSet::new();
        for pair in blocks.chunks(2) {
            crate::check_cancelled(cancelled)?;
            let even = reader.parents(memory, pair[0], pattern);
            let stage = Instant::now();
            verify_parents(catalog, even, &mut parades);
            stats.verify_parents_us += stage.elapsed().as_micros();
            if pair.len() == 2 {
                let odd = match receive.recv() {
                    Ok(odd) => odd,
                    Err(_) => {
                        crate::check_cancelled(cancelled)?;
                        let error = if worker.join().is_err() {
                            "popup parade scan worker failed"
                        } else {
                            "popup parade scan worker ended early"
                        };
                        return Err(ScanError::Message(error.into()));
                    }
                };
                // Verify candidate parents in block order even when reads finish out of order.
                let stage = Instant::now();
                verify_parents(catalog, odd, &mut parades);
                stats.verify_parents_us += stage.elapsed().as_micros();
            }
        }
        reader.account(stats);
        let worker = worker
            .join()
            .map_err(|_| ScanError::Message("popup parade scan worker failed".into()))?;
        worker.account(stats);
        Ok(parades)
    })
}

fn collect_roots(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    names: &HashMap<Vec<u8>, String>,
    parades: &HashSet<u64>,
    root_vtable: u64,
) -> Result<Vec<u64>> {
    let mut roots = Vec::new();
    for parade in parades {
        let Ok(guid) = read_guid(memory, parade.saturating_add(8)) else {
            continue;
        };
        if names
            .get(guid.as_slice())
            .is_none_or(|name| name != PARADE_NAME)
        {
            continue;
        }
        let vector = read_bytes(memory, parade.saturating_add(profile.group_vector), 16)?;
        let begin = u64::from_le_bytes(vector[0..8].try_into().expect("8 bytes"));
        let end = u64::from_le_bytes(vector[8..16].try_into().expect("8 bytes"));
        if end < begin || (end - begin) % 8 != 0 || end - begin > (MAX_STREAMS as u64) * 8 {
            continue;
        }
        let data = read_bytes(memory, begin, (end - begin) as usize)?;
        for chunk in data.as_chunks::<8>().0 {
            let root = u64::from_le_bytes(*chunk);
            if root == 0 {
                continue;
            }
            if read_u64(memory, root).ok() != Some(root_vtable) {
                continue;
            }
            if read_u64(memory, root.saturating_add(32)).ok() != Some(*parade) {
                continue;
            }
            roots.push(root);
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots)
}

fn collect_rows(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    names: &HashMap<Vec<u8>, String>,
    roots: &[u64],
    adopted: bool,
) -> Result<(Vec<ParameterRow>, Option<u128>)> {
    let mut rows = Vec::new();
    let mut named_tree_us = None;
    for root in roots {
        let effect = read_guid(memory, root.saturating_add(8))
            .ok()
            .and_then(|guid| names.get(guid.as_slice()).cloned())
            .unwrap_or_default();
        let start = (profile.named_tree || adopted).then(Instant::now);
        let (children, tree) = child_streams(memory, profile, root, adopted)?;
        if let Some(start) = start.filter(|_| tree) {
            *named_tree_us.get_or_insert(0) += start.elapsed().as_micros();
        }
        for (address, guid) in children {
            push_row(memory, names, root, &effect, address, guid, &mut rows)?;
        }
    }
    Ok((rows, named_tree_us))
}

fn collect_parameters(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    names: &HashMap<Vec<u8>, String>,
    roots: &[u64],
    adopted: bool,
) -> Result<Vec<ParameterEntry>> {
    let mut rows = Vec::new();
    for root in roots {
        let effect = read_guid(memory, root.saturating_add(8))
            .ok()
            .and_then(|guid| names.get(guid.as_slice()).cloned())
            .unwrap_or_default();
        if effect.is_empty() {
            continue;
        }
        for (address, guid) in child_streams(memory, profile, root, adopted)?.0 {
            if read_guid(memory, address.saturating_add(8))? != guid {
                return Err(ScanError::Message("参数归属 GUID 校验失败".into()));
            }
            if read_u64(memory, address.saturating_add(32))? != *root {
                return Err(ScanError::Message("参数归属 parent 校验失败".into()));
            }
            let parameter = names.get(guid.as_slice()).cloned().unwrap_or_default();
            if parameter.is_empty() {
                continue;
            }
            let Some(pf_name) = read_pf_name(memory, address, &profile.encoding)? else {
                continue;
            };
            let (display_name, display_cache_ok) =
                read_display_name(memory, address, profile.display_cache, &pf_name);
            if display_name.is_empty() {
                continue;
            }
            rows.push(ParameterEntry {
                effect_match_name: effect.clone(),
                match_name: parameter.clone(),
                display_name,
                pf_name,
                address,
                guid,
                parent: *root,
                path: vec![PARADE_NAME.to_owned(), effect.clone(), parameter],
                display_cache_ok,
            });
        }
    }
    Ok(rows)
}

type ChildStreams = Vec<(u64, [u8; 16])>;

fn child_streams(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    root: &u64,
    adopted: bool,
) -> Result<(ChildStreams, bool)> {
    if profile.named_tree {
        return Ok((
            tree_children(memory, root.saturating_add(profile.named_map))?,
            true,
        ));
    }
    if profile.named_vector {
        let vector = read_bytes(memory, root.saturating_add(profile.group_vector), 16)?;
        let begin = u64::from_le_bytes(vector[0..8].try_into().expect("8 bytes"));
        let end = u64::from_le_bytes(vector[8..16].try_into().expect("8 bytes"));
        if end < begin || (end - begin) % 8 != 0 || end - begin > (MAX_STREAMS as u64) * 8 {
            return Err(ScanError::Message("参数向量结构不符".into()));
        }
        if end == begin {
            return Ok((Vec::new(), false));
        }
        let data = read_bytes(memory, begin, (end - begin) as usize)?;
        let mut out = Vec::with_capacity(data.len() / 8);
        for chunk in data.as_chunks::<8>().0 {
            let address = u64::from_le_bytes(*chunk);
            if address == 0 {
                continue;
            }
            out.push((address, read_guid(memory, address.saturating_add(8))?));
        }
        return Ok((out, false));
    }

    let container = root.saturating_add(profile.named_map);
    if adopted {
        return fit_named_container(memory, *root, container);
    }
    Ok((linked_children(memory, container)?, false))
}

fn linked_children(memory: &dyn ReadOnlyMemory, container: u64) -> Result<ChildStreams> {
    let head = read_u64(memory, container)?;
    let mut node = read_u64(memory, head)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while node != 0 && node != head {
        if !seen.insert(node) || seen.len() > MAX_STREAMS {
            return Err(ScanError::Message("参数列表循环或过大".into()));
        }
        let data = read_bytes(memory, node, 40)?;
        let address = u64::from_le_bytes(data[32..40].try_into().expect("8 bytes"));
        let guid: [u8; 16] = data[16..32].try_into().expect("16 bytes");
        if address != 0 {
            out.push((address, guid));
        }
        node = u64::from_le_bytes(data[0..8].try_into().expect("8 bytes"));
    }
    Ok(out)
}

fn fit_named_container(
    memory: &dyn ReadOnlyMemory,
    root: u64,
    container: u64,
) -> Result<(ChildStreams, bool)> {
    // The same TDB count getter serves both MSVC containers. Distinguish them
    // by the complete node walk and every stream's GUID and owning root.
    let count = read_u64(memory, container.saturating_add(8))?;
    if count > MAX_STREAMS as u64 {
        return Err(ScanError::Message("适配参数容器数量超出范围".into()));
    }
    let verified = |children: Result<ChildStreams>| -> Option<ChildStreams> {
        children.ok().filter(|children| {
            children.len() as u64 == count
                && children.iter().all(|(address, guid)| {
                    read_guid(memory, address.saturating_add(8)).ok().as_ref() == Some(guid)
                        && read_u64(memory, address.saturating_add(32)).ok() == Some(root)
                })
        })
    };
    let linked = verified(linked_children(memory, container));
    let tree = verified(tree_children(memory, container));
    match (linked, tree) {
        (Some(linked), Some(tree)) if linked == tree => Ok((tree, true)),
        (Some(linked), None) => Ok((linked, false)),
        (None, Some(tree)) => Ok((tree, true)),
        _ => Err(ScanError::Message(format!(
            "适配参数容器未通过数量和归属校验（根节点 0x{root:X}，数量 {count}）"
        ))),
    }
}

/// MSVC `std::map` named group layout used by AE 26.5.
///
/// Sentinel head: `_Left/_Parent/_Right/_Color` then `_Isnil` at +0x19.
/// Each value node stores the parameter stream at +0x30 and its 16-byte
/// identifier key at +0x20. This mirrors Python `_tree_children`.
fn tree_children(memory: &dyn ReadOnlyMemory, container: u64) -> Result<Vec<(u64, [u8; 16])>> {
    let head = read_u64(memory, container)?;
    let size = read_u64(memory, container.saturating_add(8))?;
    if head == 0 || size > MAX_STREAMS as u64 {
        return Err(ScanError::Message("参数树结构不符".into()));
    }
    let header = read_bytes(memory, head, 0x38)?;
    if header[0x19] != 1 {
        return Err(ScanError::Message("参数树结构不符".into()));
    }
    let mut at = node_u64(&header, 0)?;
    let mut seen = HashSet::new();
    let mut steps = 0usize;
    let mut out = Vec::new();
    while at != head {
        let node = read_bytes(memory, at, 0x38)?;
        if node[0x19] != 0 {
            return Err(ScanError::Message("参数树结构不符".into()));
        }
        if !seen.insert(at) || seen.len() > MAX_STREAMS {
            return Err(ScanError::Message("参数列表循环或过大,已停止".into()));
        }
        let address = node_u64(&node, 0x30)?;
        let guid: [u8; 16] = node[0x20..0x30].try_into().expect("16 bytes");
        if address != 0 {
            out.push((address, guid));
        }

        let right = node_u64(&node, 0x10)?;
        if !node_is_nil(memory, right)? {
            at = right;
            while !node_is_nil(memory, node_u64(&read_bytes(memory, at, 0x38)?, 0)?)? {
                at = node_u64(&read_bytes(memory, at, 0x38)?, 0)?;
                steps += 1;
                if steps > 65_536 {
                    return Err(ScanError::Message("参数列表循环或过大,已停止".into()));
                }
            }
        } else {
            let mut child = at;
            let mut parent = node_u64(&node, 0x08)?;
            loop {
                if node_is_nil(memory, parent)? {
                    break;
                }
                let parent_node = read_bytes(memory, parent, 0x38)?;
                if node_u64(&parent_node, 0x10)? != child {
                    break;
                }
                child = parent;
                parent = node_u64(&parent_node, 0x08)?;
                steps += 1;
                if steps > 65_536 {
                    return Err(ScanError::Message("参数列表循环或过大,已停止".into()));
                }
            }
            at = parent;
        }
    }
    if seen.len() as u64 != size {
        return Err(ScanError::Message("参数树结构不符".into()));
    }
    Ok(out)
}

fn node_is_nil(memory: &dyn ReadOnlyMemory, address: u64) -> Result<bool> {
    if address == 0 {
        return Err(ScanError::Message("参数树节点为空".into()));
    }
    Ok(read_bytes(memory, address, 0x38)?[0x19] == 1)
}

fn node_u64(node: &[u8], offset: usize) -> Result<u64> {
    let bytes = node
        .get(offset..offset + 8)
        .ok_or_else(|| ScanError::Message("参数树节点越界".into()))?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
}

fn read_pf_name(
    memory: &dyn ReadOnlyMemory,
    address: u64,
    encoding: &str,
) -> Result<Option<String>> {
    let label = read_bytes(memory, address.saturating_add(0x40), 32)?;
    let Some(nul) = label.iter().position(|byte| *byte == 0) else {
        return Ok(None);
    };
    Ok(Some(decode_text(&label[..nul], encoding)))
}

fn read_display_name(
    memory: &dyn ReadOnlyMemory,
    address: u64,
    offset: u64,
    fallback: &str,
) -> (String, bool) {
    if offset == 0 {
        return (fallback.to_owned(), false);
    }
    let Ok(cache) = read_bytes(memory, address.saturating_add(offset), DISPLAY_CACHE_SIZE) else {
        return (fallback.to_owned(), false);
    };
    let length = u64::from_le_bytes(cache[16..24].try_into().expect("8 bytes")) as usize;
    let capacity = u64::from_le_bytes(cache[24..32].try_into().expect("8 bytes")) as usize;
    if length > capacity || capacity > MAX_PARAMETER_LABEL {
        return (fallback.to_owned(), false);
    }
    if length == 0 {
        return (fallback.to_owned(), true);
    }
    let pointer = if capacity <= 7 {
        address.saturating_add(offset)
    } else {
        u64::from_le_bytes(cache[0..8].try_into().expect("8 bytes"))
    };
    let Ok(data) = read_bytes(memory, pointer, (length + 1) * 2) else {
        return (fallback.to_owned(), false);
    };
    if data.get(data.len().saturating_sub(2)..) != Some(&[0, 0]) {
        return (fallback.to_owned(), false);
    }
    let units: Vec<u16> = data[..data.len() - 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    let Ok(text) = String::from_utf16(&units) else {
        return (fallback.to_owned(), false);
    };
    let text = text.split('\0').next().unwrap_or("").to_owned();
    (text, true)
}

fn push_row(
    memory: &dyn ReadOnlyMemory,
    names: &HashMap<Vec<u8>, String>,
    root: &u64,
    effect: &str,
    address: u64,
    guid: [u8; 16],
    rows: &mut Vec<ParameterRow>,
) -> Result<()> {
    let actual_guid = read_guid(memory, address.saturating_add(8))?;
    if actual_guid != guid {
        return Err(ScanError::Message("参数归属 GUID 校验失败".into()));
    }
    if read_u64(memory, address.saturating_add(32))? != *root {
        return Err(ScanError::Message("参数归属 parent 校验失败".into()));
    }
    let param = names.get(guid.as_slice()).cloned().unwrap_or_default();
    rows.push(ParameterRow {
        effect_match_name: effect.to_owned(),
        match_name: param,
        address,
        guid,
        parent: *root,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Region;
    use std::io;

    struct Memory(Vec<u8>);

    impl Memory {
        fn word(&mut self, address: usize, value: u64) {
            self.0[address..address + 8].copy_from_slice(&value.to_le_bytes());
        }
    }

    impl ReadOnlyMemory for Memory {
        fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>> {
            let at = address as usize;
            self.0
                .get(at..at.saturating_add(size))
                .map(<[u8]>::to_vec)
                .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
        }

        fn region_at(&self, _: u64) -> Option<Region> {
            None
        }

        fn regions(&self) -> Vec<Region> {
            Vec::new()
        }
    }

    #[test]
    fn parallel_scan_keeps_block_overlap_owner_checks_and_failed_reads() {
        const ROOT_VTABLE: u64 = 0x0000_7ff0_f8c2_d260;
        let profile: Profile =
            serde_json::from_value(serde_json::json!({"version":"test","flt_sha":"test"})).unwrap();
        let mut memory = Memory(vec![0; BLOCK + 0x2000]);
        let valid = 0x300;
        let wrong = 0x400;
        let other = 0x500;
        let across_boundary = BLOCK - 8;
        memory.0[valid + 8..valid + 24].fill(7);
        memory.0[wrong + 8..wrong + 24].fill(8);
        memory.0[other + 8..other + 24].fill(7);
        memory.word(across_boundary, ROOT_VTABLE);
        memory.word(across_boundary + 32, valid as u64);
        memory.word(BLOCK + 0x200, ROOT_VTABLE);
        memory.word(BLOCK + 0x220, wrong as u64);
        memory.word(BLOCK + 0x1200, ROOT_VTABLE);
        memory.word(BLOCK + 0x1220, other as u64);
        let catalog = Catalog {
            memory: &memory,
            profile: &profile,
            tdb_base: 0,
            root_vtable: ROOT_VTABLE,
            names: HashMap::from([(vec![7; 16], PARADE_NAME.to_owned())]),
            match_pool_rva: 0,
            match_pool_discovered: false,
            adopted: false,
        };
        let blocks = [
            (0, BLOCK + PARADE_SCAN_OVERLAP),
            ((BLOCK + 0x3000) as u64, 0x1000),
            (BLOCK as u64, 0x1000),
            ((BLOCK + 0x1000) as u64, 0x1000),
        ];
        let mut serial = ParadeSearchStats::default();
        let mut parallel = ParadeSearchStats::default();
        let expected =
            scan_parade_blocks(&memory, &catalog, &blocks, &mut serial, &|| false).unwrap();
        let actual =
            scan_parade_blocks_concurrently(&memory, &catalog, &blocks, &mut parallel, &|| false)
                .unwrap();
        assert_eq!(expected, HashSet::from([valid as u64, other as u64]));
        assert_eq!(actual, expected);
        assert_eq!(serial.failed_reads, 1);
        assert_eq!(parallel.failed_reads, 1);
        assert_eq!(parallel.workers, 2);

        struct WorkerFailure<'a>(&'a Memory, u64);

        impl ReadOnlyMemory for WorkerFailure<'_> {
            fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>> {
                assert_ne!(address, self.1, "interrupted test worker");
                self.0.read(address, size)
            }

            fn region_at(&self, address: u64) -> Option<Region> {
                self.0.region_at(address)
            }

            fn regions(&self) -> Vec<Region> {
                self.0.regions()
            }
        }

        let failure = scan_parade_blocks_concurrently(
            &WorkerFailure(&memory, blocks[1].0),
            &catalog,
            &blocks,
            &mut ParadeSearchStats::default(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(failure.to_string(), "popup parade scan worker failed");

        let cancelled = scan_parade_blocks_concurrently(
            &memory,
            &catalog,
            &blocks,
            &mut ParadeSearchStats::default(),
            &|| true,
        )
        .unwrap_err();
        assert!(matches!(cancelled, ScanError::Io(error)
            if error.kind() == io::ErrorKind::Interrupted));
    }

    #[test]
    fn adopted_layout_identifies_the_container_and_requires_each_child_owner() {
        const ROOT: usize = 0x1000;
        const CONTAINER: usize = 0x1220;
        const HEAD: usize = 0x2000;
        const NODE: usize = 0x2100;
        const STREAM: usize = 0x3000;
        let guid = [0x4a; 16];
        for tree in [false, true] {
            let mut memory = Memory(vec![0; 0x4000]);
            memory.word(CONTAINER, HEAD as u64);
            memory.word(CONTAINER + 8, 1);
            memory.word(HEAD, NODE as u64);
            memory.word(NODE, HEAD as u64);
            memory.word(STREAM + 32, ROOT as u64);
            memory.0[STREAM + 8..STREAM + 24].copy_from_slice(&guid);
            if tree {
                memory.0[HEAD + 0x19] = 1;
                memory.word(NODE + 8, HEAD as u64);
                memory.word(NODE + 0x10, HEAD as u64);
                memory.0[NODE + 0x20..NODE + 0x30].copy_from_slice(&guid);
                memory.word(NODE + 0x30, STREAM as u64);
            } else {
                memory.0[NODE + 16..NODE + 32].copy_from_slice(&guid);
                memory.word(NODE + 32, STREAM as u64);
            }
            let walk = |memory: &Memory| fit_named_container(memory, ROOT as u64, CONTAINER as u64);
            assert_eq!(walk(&memory).unwrap(), (vec![(STREAM as u64, guid)], tree));
            memory.word(STREAM + 32, (ROOT + 8) as u64);
            assert!(walk(&memory).is_err());
        }
    }
}
