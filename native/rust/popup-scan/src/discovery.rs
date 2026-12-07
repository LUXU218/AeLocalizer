//! Incremental, read-only parameter discovery.
//!
//! The state owns only region cursors and target identity. It never owns a
//! process handle and exposes no write operation; callers pass the same
//! [`Catalog`] and a [`ReadOnlyMemory`] implementation used by the scanner.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    Catalog, ParameterRow, Profile, ReadOnlyMemory, Region, Result,
    host::{Module, Process},
    read::{BLOCK, MEM_COMMIT, MEM_PRIVATE, PAGE_GUARD, PARADE_SCAN_OVERLAP, parade_parents},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryIdentity {
    pub pid: u32,
    pub creation_time: u64,
    pub image: String,
    pub flt_sha: String,
    pub tdb_sha: String,
    pub match_pool: u64,
}

impl DiscoveryIdentity {
    pub fn from_process(process: &Process, profile: &Profile, match_pool: u64) -> Self {
        Self {
            pid: process.pid(),
            creation_time: process.creation_time(),
            image: process.image().to_string_lossy().into_owned(),
            flt_sha: profile.flt_sha.clone(),
            tdb_sha: profile.tdb_sha.clone(),
            match_pool,
        }
    }

    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.pid, self.creation_time, self.image, self.flt_sha, self.tdb_sha, self.match_pool
        )
    }
}

pub struct DiscoveryOptions {
    pub deadline: Option<Instant>,
    pub cancel: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub rescan_interval: Duration,
    pub visible_streams: Vec<u64>,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            deadline: None,
            cancel: None,
            rescan_interval: Duration::from_secs(5),
            visible_streams: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveryResult {
    pub identity: DiscoveryIdentity,
    pub identity_changed: bool,
    pub parades: HashSet<u64>,
    pub roots: Vec<u64>,
    pub visible_roots: HashSet<u64>,
    pub rows: Vec<ParameterRow>,
    pub pending: bool,
    pub rows_pending: bool,
    pub discovery_pending: bool,
    pub cache_hits: usize,
    pub regions_total: usize,
    pub regions_scanned: usize,
    pub parades_found: usize,
    pub roots_found: usize,
    pub rows_found: usize,
}

#[derive(Clone, Debug, Default)]
pub struct DiscoveryState {
    identity: Option<DiscoveryIdentity>,
    layout: Option<DiscoveryLayout>,
    regions: Vec<Region>,
    index: usize,
    offset: usize,
    parades: HashSet<u64>,
    done: bool,
    next_rescan: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveryLayout {
    pub flt: Module,
    pub tdb: Module,
    pub profile: Profile,
    pub root_vtable: u64,
}

impl DiscoveryState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn identity(&self) -> Option<&DiscoveryIdentity> {
        self.identity.as_ref()
    }

    pub(crate) fn parades_for(
        &self,
        identity: &DiscoveryIdentity,
        layout: &DiscoveryLayout,
    ) -> Option<&HashSet<u64>> {
        (self.identity.as_ref() == Some(identity) && self.layout.as_ref() == Some(layout))
            .then_some(&self.parades)
    }

    pub(crate) fn scan_with_layout(
        &mut self,
        memory: &dyn ReadOnlyMemory,
        catalog: &Catalog,
        identity: &DiscoveryIdentity,
        layout: DiscoveryLayout,
        options: &DiscoveryOptions,
    ) -> Result<DiscoveryResult> {
        let layout_changed = self
            .layout
            .as_ref()
            .is_some_and(|previous| previous != &layout);
        if layout_changed {
            self.reset();
        }
        let mut result = self.scan(memory, catalog, identity, options)?;
        self.layout = Some(layout);
        result.identity_changed |= layout_changed;
        Ok(result)
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_pending(&self) -> bool {
        !self.done
    }

    pub fn request_rescan(&mut self) {
        self.next_rescan = None;
    }

    /// Advance the read-only discovery state and return the current rows.
    ///
    /// A deadline or cancellation returns the rows known so far and keeps the
    /// cursor so the next call resumes. A changed target identity drops every
    /// cached address before scanning.
    pub fn scan(
        &mut self,
        memory: &dyn ReadOnlyMemory,
        catalog: &Catalog,
        identity: &DiscoveryIdentity,
        options: &DiscoveryOptions,
    ) -> Result<DiscoveryResult> {
        let now = Instant::now();
        let identity_changed = self
            .identity
            .as_ref()
            .is_some_and(|previous| previous != identity);
        if self.identity.as_ref() != Some(identity) {
            self.reset();
            self.identity = Some(identity.clone());
        }

        let (visible_parades, visible_roots) = catalog.visible_parades(&options.visible_streams)?;
        for parade in visible_parades {
            self.parades.insert(parade);
        }
        self.parades.retain(|parade| catalog.is_parade(*parade));

        // Like the Python discovery loop, an empty completed scan is not a
        // stable cache: a project switch can replace every parade at the same
        // target identity, so keep a bounded scan running.
        if self.regions.is_empty()
            || (self.done
                && (self.parades.is_empty()
                    || self.next_rescan.is_none_or(|deadline| now >= deadline)))
        {
            self.fill_regions(memory);
        }

        let cache_hits = usize::from(self.done);
        if !self.done {
            self.scan_regions(memory, catalog, options)?;
        }

        let parades = self.parades.clone();
        let mut roots = match catalog.roots(&parades) {
            Ok(roots) => roots,
            Err(error) => {
                self.recover_scan();
                return Err(error);
            }
        };
        for root in &visible_roots {
            if !roots.contains(root) {
                roots.push(*root);
            }
        }
        roots.sort_unstable();
        roots.dedup();
        let mut rows = match catalog.popup_ownership_rows(&roots) {
            Ok(rows) => rows,
            Err(error) => {
                self.recover_scan();
                return Err(error);
            }
        };
        if !visible_roots.is_empty() {
            rows.sort_by_key(|row| !visible_roots.contains(&row.parent));
        }

        let pending = !self.done;
        let regions_scanned = self
            .index
            .saturating_add(usize::from(self.offset > 0))
            .min(self.regions.len());
        Ok(DiscoveryResult {
            identity: identity.clone(),
            identity_changed,
            parades_found: parades.len(),
            roots_found: roots.len(),
            rows_found: rows.len(),
            parades,
            roots,
            visible_roots,
            rows,
            pending,
            rows_pending: false,
            discovery_pending: pending,
            cache_hits,
            regions_total: self.regions.len(),
            regions_scanned,
        })
    }

    /// Drop addresses that failed a structural check and rescan on the next
    /// call. A transient AE ownership change must not wedge discovery on a
    /// stale parade/root forever.
    fn recover_scan(&mut self) {
        self.parades.clear();
        self.index = 0;
        self.offset = 0;
        self.done = false;
        self.next_rescan = None;
    }

    fn fill_regions(&mut self, memory: &dyn ReadOnlyMemory) {
        let mut regions: Vec<Region> = memory
            .regions()
            .into_iter()
            .filter(eligible_region)
            .collect();
        regions.sort_by_key(|region| region.size);
        self.regions = regions;
        self.index = 0;
        self.offset = 0;
        self.done = self.regions.is_empty();
        self.next_rescan = None;
    }

    fn scan_regions(
        &mut self,
        memory: &dyn ReadOnlyMemory,
        catalog: &Catalog,
        options: &DiscoveryOptions,
    ) -> Result<()> {
        let pattern = catalog.root_vtable().to_le_bytes();
        let mut data = Vec::new();
        while self.index < self.regions.len() {
            let region = self.regions[self.index];
            let size = region.size;
            while self.offset < size {
                if stopped(options) {
                    return Ok(());
                }
                let offset = self.offset;
                let read_size = (BLOCK + PARADE_SCAN_OVERLAP).min(size - offset);
                let address = region.base + offset as u64;
                if data.len() < read_size {
                    data.resize(read_size, 0);
                }
                let chunk = &mut data[..read_size];
                if memory.read_into(address, chunk).is_ok() {
                    for parent in parade_parents(address, chunk, pattern) {
                        if parent != 0
                            && parent % 8 == 0
                            && !self.parades.contains(&parent)
                            && catalog.is_parade(parent)
                        {
                            self.parades.insert(parent);
                        }
                    }
                }
                self.offset = offset.saturating_add(BLOCK).min(size);
            }
            self.index += 1;
            self.offset = 0;
        }
        self.done = true;
        self.next_rescan = Some(Instant::now() + options.rescan_interval);
        Ok(())
    }
}

fn eligible_region(region: &Region) -> bool {
    region.size > 0
        && region.state == MEM_COMMIT
        && region.kind == MEM_PRIVATE
        && region.protect & PAGE_GUARD == 0
        && matches!(region.protect & 0xFF, 0x04 | 0x08)
}

fn stopped(options: &DiscoveryOptions) -> bool {
    options.cancel.as_ref().is_some_and(|cancel| cancel())
        || options
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
}
