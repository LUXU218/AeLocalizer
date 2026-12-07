use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs, io,
    path::{Path, PathBuf},
};

use aelocalizer_core::{
    inventory::{Inventory, PluginGroup},
    runtime_dictionary,
};
use aelocalizer_dictionary::DictStore;
use aelocalizer_engine_api::PROTOCOL;
use aelocalizer_guard_runtime::{HOST_BINARY, LockState, sys};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Error, names};

pub(crate) struct GuardPackage {
    pub(crate) binary: PathBuf,
    pub(crate) version: String,
}

#[derive(Deserialize)]
struct GuardManifest {
    schema: u32,
    runtime: String,
    protocol: String,
    target: String,
    binary: String,
    version: String,
    sha256: String,
}

impl GuardPackage {
    pub(crate) fn directory() -> Option<PathBuf> {
        Some(
            env::current_exe()
                .ok()?
                .parent()?
                .join("resources/rust-guard"),
        )
    }

    pub(crate) fn verify(directory: &Path) -> Result<Self, Error> {
        let manifest: GuardManifest =
            serde_json::from_slice(&fs::read(directory.join("version.json"))?)?;
        if manifest.schema != 1
            || manifest.runtime != "rust-guard"
            || manifest.protocol != PROTOCOL
            || manifest.target != "x86_64-pc-windows-msvc"
            || manifest.binary != HOST_BINARY
            || manifest.version.is_empty()
        {
            return Err(Error::Input("便携包的 Rust 引擎清单无效"));
        }
        let binary = directory.join(HOST_BINARY);
        let mut file = fs::File::open(&binary)?;
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash)?;
        if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&manifest.sha256) {
            return Err(Error::Input("便携包的 Rust 引擎文件校验失败"));
        }
        Ok(Self {
            binary,
            version: manifest.version,
        })
    }
}

pub(crate) fn owns_runtime(paths: &sys::RuntimePaths, directory: &Path) -> bool {
    let image = sys::normalize_image(&directory.join(HOST_BINARY).to_string_lossy());
    if let LockState::Alive(owner) = sys::inspect_lock(paths) {
        return owner.image == image;
    }
    sys::read_start_record(paths).is_some_and(|owner| {
        sys::process_identity(owner.pid)
            .ok()
            .flatten()
            .is_some_and(|process| process.ctime == owner.ctime && process.image == image)
    })
}

pub(crate) fn publish(root: &Path, inventory: &Inventory, store: &DictStore) -> Result<(), Error> {
    let words: BTreeMap<_, _> = store
        .resolve()
        .iter()
        .filter(|(_, row)| !row.zh.is_empty())
        .map(|(key, row)| (key.clone(), row.zh.clone()))
        .collect();
    let mut titles = words.clone();
    titles.extend(names::packaged_effect_names(store)?);
    titles.retain(|en, zh| valid_title(en) && valid_title(zh) && en != zh && !en.contains('|'));

    let mut payload: serde_json::Map<_, _> = words
        .into_iter()
        .chain(store.auto_param_entries())
        .chain(store.auto_popup_entries())
        .map(|(en, zh)| (en, Value::String(zh)))
        .collect();
    if let Some(overrides) = store.scoped_popup_overrides() {
        payload.extend(overrides.iter().map(|(en, zh)| (en.clone(), json!(zh))));
        payload.insert("\u{1f}scoped_popup_in_payload".into(), json!(true));
    }
    if let Some(language) = scope(inventory, |group| group.channels.language) {
        payload.insert("\u{1f}plugin_scope".into(), json!(language));
    }
    payload.insert(
        "\u{1f}effect_titles".into(),
        json!({"scope":scope(inventory, |group| group.channels.effect), "translations":titles}),
    );
    let path = root.join("engine_dict/extra_overrides.json");
    fs::create_dir_all(path.parent().expect("engine dictionary path"))?;
    runtime_dictionary::publish(&path, &serde_json::to_vec(&payload)?)?;
    Ok(())
}

fn valid_title(text: &str) -> bool {
    !text.is_empty() && !text.contains('\0') && text.encode_utf16().count() <= 512
}

fn scope(inventory: &Inventory, channel: impl Fn(&PluginGroup) -> bool) -> Option<BTreeSet<&str>> {
    let mut included = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    let mut unrestricted = !inventory.groups.is_empty();
    for group in &inventory.groups {
        let target = if group.selected && channel(group) {
            &mut included
        } else {
            unrestricted = false;
            &mut excluded
        };
        target.extend(
            group
                .files
                .iter()
                .flat_map(|file| file.match_names.iter())
                .map(String::as_str),
        );
    }
    (!unrestricted).then(|| included.difference(&excluded).copied().collect())
}
