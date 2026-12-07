//! Persistent popup baseline.
//!
//! A translated definition may still be in memory when the guard restarts.
//! The baseline records the pre-translation bytes together with the exact
//! owner (address/GUID/parent/stream pointer), so a later session can restore
//! English only when the same live record is back. A recycled pointer never
//! inherits another record's original text.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use aelocalizer_popup_write::RecordIdentity;

pub const BASELINE_RELATIVE: &str = "guard_runtime/popup_baseline.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub raw: String,
    #[serde(default)]
    pub last: String,
    #[serde(default)]
    pub capacity: u64,
    #[serde(default)]
    pub address: u64,
    #[serde(default)]
    pub guid: String,
    #[serde(default)]
    pub parent: u64,
    #[serde(default)]
    pub pointer: u64,
}

impl BaselineEntry {
    pub fn from_identity(identity: &RecordIdentity, raw: &[u8]) -> Self {
        Self {
            raw: hex::encode(raw),
            last: String::new(),
            capacity: raw.len() as u64 + 1,
            address: identity.address,
            guid: identity.guid.clone(),
            parent: identity.parent,
            pointer: identity.pointer,
        }
    }

    pub fn matches_owner(&self, identity: &RecordIdentity) -> bool {
        self.address == identity.address
            && self.parent == identity.parent
            && self.pointer == identity.pointer
            && self.guid.eq_ignore_ascii_case(&identity.guid)
    }

    /// The stored original applies only while memory still shows either the
    /// original bytes or the last text this session wrote.
    pub fn covers(&self, current: &[u8]) -> bool {
        if self.raw.eq_ignore_ascii_case(&hex::encode(current)) {
            return true;
        }
        !self.last.is_empty() && self.last.eq_ignore_ascii_case(&hex::encode(current))
    }

    pub fn original(&self) -> Option<Vec<u8>> {
        hex::decode(&self.raw).ok()
    }

    pub fn last_bytes(&self) -> Option<Vec<u8>> {
        if self.last.is_empty() {
            None
        } else {
            hex::decode(&self.last).ok()
        }
    }

    /// Mirror the Python runtime: a persisted entry proves the original text
    /// but never proves the old allocation capacity.
    pub fn conservative_capacity(&self, current: &[u8]) -> u64 {
        current
            .len()
            .max(self.original().map_or(0, |value| value.len())) as u64
            + 1
    }
}

pub fn baseline_key(identity: &str, effect: &str, parameter: &str) -> String {
    format!("{identity}|{effect}|{parameter}")
}

#[derive(Clone, Debug)]
pub struct BaselineStore {
    path: PathBuf,
    entries: BTreeMap<String, BaselineEntry>,
}

impl BaselineStore {
    pub fn load(data_root: &Path) -> Self {
        let path = data_root.join(BASELINE_RELATIVE);
        let entries = Self::read_entries(&path).unwrap_or_default();
        Self { path, entries }
    }

    fn read_entries(path: &Path) -> io::Result<BTreeMap<String, BaselineEntry>> {
        serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, key: &str) -> Option<&BaselineEntry> {
        self.entries.get(key)
    }

    pub fn insert(&mut self, key: String, entry: BaselineEntry) {
        self.entries.insert(key, entry);
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    pub(crate) fn discard_exited(&mut self, pid: u32, creation_time: u64) -> io::Result<()> {
        let prior_count = self.entries.len();
        self.entries.retain(|key, entry| {
            let mut fields = key.rsplitn(5, '|');
            let (Some(pointer), Some(address), Some(created), Some(owner), Some(_)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                return true;
            };
            owner.parse::<u32>().ok() != Some(pid)
                || created.parse::<u64>().ok() != Some(creation_time)
                || u64::from_str_radix(address, 16).ok() != Some(entry.address)
                || u64::from_str_radix(pointer, 16).ok() != Some(entry.pointer)
        });
        if self.entries.len() != prior_count {
            self.save()?;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A clean restore leaves an empty JSON object on disk. Verify that
    /// exact state again before omitting the initial OFF recovery scan.
    pub(crate) fn confirms_empty(&mut self) -> bool {
        if !self.entries.is_empty() {
            return false;
        }
        match Self::read_entries(&self.path) {
            Ok(entries) => {
                self.entries = entries;
                self.entries.is_empty()
            }
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec(&self.entries).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &self.path)
    }
}
