//! Effect/parameter ownership and write isolation.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

use crate::Target;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerKey {
    pub address: u64,
    pub guid: String,
    pub parent: u64,
    pub effect_match_name: String,
    pub match_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedParameter {
    pub address: u64,
    pub guid: [u8; 16],
    pub parent: u64,
    pub effect_match_name: String,
    pub match_name: String,
}

impl OwnedParameter {
    pub fn key(&self) -> OwnerKey {
        OwnerKey {
            address: self.address,
            guid: hex::encode(self.guid),
            parent: self.parent,
            effect_match_name: self.effect_match_name.clone(),
            match_name: self.match_name.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipReport {
    pub generation: u64,
    pub owners: usize,
    pub blocked: Vec<u64>,
    pub conflicts: usize,
}

#[derive(Clone, Debug, Default)]
pub struct EffectScope {
    names: Option<BTreeSet<String>>,
}

impl EffectScope {
    pub fn all() -> Self {
        Self { names: None }
    }

    pub fn only(names: impl IntoIterator<Item = String>) -> Self {
        Self {
            names: Some(names.into_iter().collect()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.names.as_ref().is_some_and(BTreeSet::is_empty)
    }

    pub fn allows(&self, effect_match_name: &str) -> bool {
        self.names
            .as_ref()
            .is_none_or(|names| names.contains(effect_match_name))
    }

    pub fn names(&self) -> Option<&BTreeSet<String>> {
        self.names.as_ref()
    }
}

pub struct OwnershipRegistry {
    target: Option<Target>,
    generation: u64,
    owners: HashMap<u64, OwnerKey>,
    blocked: HashSet<u64>,
    effect_roots: BTreeMap<String, BTreeSet<u64>>,
}

impl Default for OwnershipRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnershipRegistry {
    pub fn new() -> Self {
        Self {
            target: None,
            generation: 0,
            owners: HashMap::new(),
            blocked: HashSet::new(),
            effect_roots: BTreeMap::new(),
        }
    }

    pub fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn owners(&self) -> &HashMap<u64, OwnerKey> {
        &self.owners
    }

    pub fn blocked(&self) -> &HashSet<u64> {
        &self.blocked
    }

    pub fn effect_roots(&self) -> &BTreeMap<String, BTreeSet<u64>> {
        &self.effect_roots
    }

    pub fn update(&mut self, target: &Target, rows: &[OwnedParameter]) -> OwnershipReport {
        if self.target.as_ref() != Some(target) {
            self.target = Some(target.clone());
            self.owners.clear();
            self.blocked.clear();
            self.effect_roots.clear();
        }
        self.generation = self.generation.saturating_add(1);
        let mut by_address: HashMap<u64, Vec<OwnerKey>> = HashMap::new();
        for row in rows {
            if row.address == 0 || row.effect_match_name.is_empty() || row.match_name.is_empty() {
                continue;
            }
            by_address.entry(row.address).or_default().push(row.key());
        }
        let mut owners = HashMap::new();
        let mut blocked = HashSet::new();
        let mut effect_roots: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        for (address, candidates) in by_address {
            let unique: HashSet<&OwnerKey> = candidates.iter().collect();
            if unique.len() != 1 {
                blocked.insert(address);
                continue;
            }
            let owner = candidates.into_iter().next().expect("one owner");
            effect_roots
                .entry(owner.effect_match_name.clone())
                .or_default()
                .insert(owner.parent);
            owners.insert(address, owner);
        }
        let conflicts = blocked.len();
        self.owners = owners;
        self.blocked = blocked;
        self.effect_roots = effect_roots;
        OwnershipReport {
            generation: self.generation,
            owners: self.owners.len(),
            blocked: self.blocked.iter().copied().collect(),
            conflicts,
        }
    }

    pub fn is_live(&self, owner: &OwnerKey, generation: u64) -> bool {
        generation == self.generation
            && !self.blocked.contains(&owner.address)
            && self.owners.get(&owner.address) == Some(owner)
    }

    pub fn owner(&self, address: u64) -> Option<&OwnerKey> {
        self.owners.get(&address)
    }

    pub fn is_blocked(&self, address: u64) -> bool {
        self.blocked.contains(&address)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error("effect-owner:stale-generation")]
    StaleGeneration,
    #[error("effect-owner:address-blocked")]
    AddressBlocked,
    #[error("effect-owner:not-owned")]
    NotOwned,
    #[error("effect-owner:duplicate-write")]
    DuplicateWrite,
}

#[derive(Default)]
pub struct WriteLedger {
    entries: HashMap<u64, (u64, OwnerKey)>,
}

impl WriteLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn written(&self) -> &HashMap<u64, (u64, OwnerKey)> {
        &self.entries
    }

    pub fn reserve(
        &mut self,
        registry: &OwnershipRegistry,
        owner: &OwnerKey,
        generation: u64,
    ) -> Result<(), LedgerError> {
        if !registry.is_live(owner, generation) {
            return Err(if registry.is_blocked(owner.address) {
                LedgerError::AddressBlocked
            } else if generation != registry.generation() {
                LedgerError::StaleGeneration
            } else {
                LedgerError::NotOwned
            });
        }
        if let Some((existing_generation, existing)) = self.entries.get(&owner.address) {
            if *existing_generation == generation && existing == owner {
                return Err(LedgerError::DuplicateWrite);
            }
            if existing != owner {
                return Err(LedgerError::AddressBlocked);
            }
        }
        self.entries
            .insert(owner.address, (generation, owner.clone()));
        Ok(())
    }

    pub fn release(&mut self, address: u64) {
        self.entries.remove(&address);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

pub type SharedLedger = Arc<Mutex<WriteLedger>>;
