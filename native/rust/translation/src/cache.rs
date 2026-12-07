use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::prompt::python_json;
use crate::{Glossary, PROMPT_VERSION, TermContext};

#[derive(Default)]
struct CacheData {
    entries: BTreeMap<String, Value>,
    dirty: BTreeSet<String>,
}

#[derive(Clone, Default)]
pub struct Cache {
    path: Option<PathBuf>,
    data: Arc<Mutex<CacheData>>,
}

impl Cache {
    pub fn open(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Self::default();
        }
        let entries = File::open(path)
            .ok()
            .and_then(|file| serde_json::from_reader(file).ok())
            .unwrap_or_default();
        Self {
            path: Some(path.into()),
            data: Arc::new(Mutex::new(CacheData {
                entries,
                dirty: BTreeSet::new(),
            })),
        }
    }

    pub fn key(
        en: &str,
        plugin: &str,
        glossary: &str,
        model: &str,
        effect: &str,
        context: Option<&TermContext>,
    ) -> String {
        let mut hash = Sha256::new();
        let mut context = context.map_or_else(|| json!({}), |row| json!(row));
        sort_object_keys(&mut context);
        let context = python_json(&context);
        for part in [
            en,
            plugin,
            glossary,
            model,
            PROMPT_VERSION,
            effect,
            &context,
        ] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        let bytes = hash.finalize();
        bytes[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let mut data = self.data.lock().expect("cache data lock");
        match data.entries.get(key) {
            Some(Value::String(text)) => Some(text.clone()),
            Some(value) if !value.is_null() => {
                data.entries.remove(key);
                data.dirty.insert(key.into());
                None
            }
            _ => None,
        }
    }

    pub fn put(&self, key: String, zh: String) {
        let mut data = self.data.lock().expect("cache data lock");
        data.dirty.insert(key.clone());
        data.entries.insert(key, Value::String(zh));
    }

    pub fn pop(&self, key: &str) {
        let mut data = self.data.lock().expect("cache data lock");
        if data.entries.remove(key).is_some() {
            data.dirty.insert(key.into());
        }
    }

    pub fn len(&self) -> usize {
        self.data.lock().expect("cache data lock").entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn flush(&self) -> io::Result<()> {
        let mut data = self.data.lock().expect("cache data lock");
        let Some(path) = self.path.as_ref().filter(|_| !data.dirty.is_empty()) else {
            return Ok(());
        };
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.lock()?;
        let mut combined = match File::open(path) {
            Ok(file) => {
                serde_json::from_reader::<_, BTreeMap<String, Value>>(file).unwrap_or_default()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        for key in &data.dirty {
            if let Some(value) = data.entries.get(key) {
                combined.insert(key.clone(), value.clone());
            } else {
                combined.remove(key);
            }
        }
        let mut temporary = NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut temporary, &combined)?;
        temporary.flush()?;
        temporary.as_file().sync_all()?;
        temporary.persist(path)?;
        data.entries = combined;
        data.dirty.clear();
        Ok(())
    }
}

fn sort_object_keys(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.sort_keys();
            for child in object.values_mut() {
                sort_object_keys(child);
            }
        }
        Value::Array(array) => array.iter_mut().for_each(sort_object_keys),
        _ => {}
    }
}

pub fn glossary_version(glossary: &Glossary) -> String {
    let mut hash = Sha256::new();
    for (key, term) in glossary {
        hash.update(key.as_bytes());
        hash.update([0]);
        hash.update(term.zh.as_bytes());
        hash.update([u8::from(term.strict)]);
    }
    let bytes = hash.finalize();
    bytes[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
