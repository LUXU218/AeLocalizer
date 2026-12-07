//! Read-only plugin inventory and compatible saved choices.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};

use encoding_rs::GBK;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::plugin_metadata::pipl_records;

const PLUGIN_EXTENSIONS: &[&str] = &["aex", "aexx"];
const INSTALL_FOLDERS: &[&str] = &[r"C:\Program Files\Adobe", r"C:\Program Files (x86)\Adobe"];
const COMMON_MEDIA_CORE: &str = r"C:\Program Files\Adobe\Common\Plug-ins\7.0\MediaCore";

#[derive(Debug, Clone, Serialize)]
pub struct AeInstall {
    pub version: String,
    pub root: PathBuf,
}

pub fn ae_installs() -> Vec<AeInstall> {
    let mut installs = Vec::new();
    for folder in INSTALL_FOLDERS {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.to_lowercase().starts_with("adobe after effects") || !entry.path().is_dir() {
                continue;
            }
            if let Some(version) = name.split_whitespace().last() {
                installs.push(AeInstall {
                    version: version.into(),
                    root: entry.path(),
                });
            }
        }
    }
    installs.sort_by(|a, b| b.version.cmp(&a.version));
    installs
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NameOrigin {
    #[default]
    None,
    Pipl,
    Filename,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Plugin {
    pub path: PathBuf,
    pub file_name: String,
    pub display_name: String,
    pub match_name: String,
    #[serde(skip)]
    pub match_names: Vec<String>,
    pub category: String,
    pub size: u64,
    pub has_pipl: bool,
    pub name_origin: NameOrigin,
    pub name_capacity: Option<usize>,
    pub error: String,
}

impl Plugin {
    pub fn read(path: &Path) -> Self {
        match fs::read(path) {
            Ok(data) => Self::from_metadata(path, &data),
            Err(error) => Self {
                path: path.into(),
                file_name: file_name(path),
                size: fs::metadata(path).map_or(0, |meta| meta.len()),
                error: format!("读取失败: {error}"),
                ..Self::default()
            },
        }
    }

    pub fn from_metadata(path: &Path, data: &[u8]) -> Self {
        let mut plugin = Self {
            path: path.into(),
            file_name: file_name(path),
            size: data.len() as u64,
            ..Self::default()
        };
        for record in pipl_records(data) {
            plugin.has_pipl = true;
            let value = &data[record.offset..record.offset + record.length];
            match record.attr {
                "eman" if plugin.display_name.is_empty() => {
                    plugin.display_name = resolve_name_reference(&decode_pipl(value));
                    plugin.name_origin = NameOrigin::Pipl;
                    plugin.name_capacity = Some(record.length);
                }
                "ANMe" => {
                    let name = decode_pipl(value);
                    if !name.is_empty() {
                        if plugin.match_name.is_empty() {
                            plugin.match_name.clone_from(&name);
                        }
                        plugin.match_names.push(name);
                    }
                }
                "gtac" if plugin.category.is_empty() => plugin.category = decode_pipl(value),
                _ => {}
            }
        }
        if plugin.display_name.is_empty() {
            plugin.display_name = stem(&plugin.file_name).into();
            plugin.name_origin = NameOrigin::Filename;
            plugin.name_capacity = None;
        }
        plugin
    }

    pub fn builtin_adobe(&self) -> bool {
        normalized_path(&self.path)
            .split_once("\\plug-ins\\effects\\")
            .is_some_and(|(_, remaining)| !remaining.contains('\\'))
    }
}

fn decode_pipl(value: &[u8]) -> String {
    let value = value.split(|byte| *byte == 0).next().unwrap_or_default();
    if let Some(label) = GBK.decode_without_bom_handling_and_without_replacement(value) {
        return label.into_owned();
    }
    if let Ok(label) = std::str::from_utf8(value) {
        return label.into();
    }
    value.iter().copied().map(char::from).collect()
}

fn resolve_name_reference(name: &str) -> String {
    let name = name.trim();
    if !name.starts_with("$$$") {
        return name.into();
    }
    if let Some((_, label)) = name.split_once('=') {
        let label = label.trim();
        if !label.is_empty() {
            return label.into();
        }
    }
    let tail = name
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim();
    if tail.is_empty() {
        name.into()
    } else {
        tail.into()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn stem(file: &str) -> &str {
    Path::new(file)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(file)
}

fn normalized_path(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Channels {
    pub effect: bool,
    pub language: bool,
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            effect: false,
            language: true,
        }
    }
}

impl Channels {
    fn from_saved(channels: Option<Vec<String>>) -> Self {
        let Some(channels) = channels else {
            return Self::default();
        };
        Self {
            effect: channels.iter().any(|value| value == "effect"),
            // Old saves could have only the dropdown bit. Parameters own the paired setting.
            language: channels.iter().any(|value| value == "param"),
        }
    }

    fn saved(self) -> Vec<String> {
        let mut result = Vec::new();
        if self.effect {
            result.push("effect".into());
        }
        if self.language {
            result.extend(["param".into(), "enum".into()]);
        }
        result
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginGroup {
    pub id: String,
    pub label: String,
    pub vendor: String,
    pub files: Vec<Plugin>,
    pub selected: bool,
    pub channels: Channels,
}

impl PluginGroup {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn effects_count(&self) -> usize {
        self.files
            .iter()
            .filter(|plugin| plugin.name_origin == NameOrigin::Pipl)
            .count()
    }

    pub fn builtin_adobe(&self) -> bool {
        !self.files.is_empty() && self.files.iter().all(Plugin::builtin_adobe)
    }

    pub fn has_error(&self) -> bool {
        self.files.iter().any(|plugin| !plugin.error.is_empty())
    }

    fn new(prefix: &str, label: String, files: Vec<Plugin>) -> Self {
        let base = if prefix.is_empty() {
            files[0].file_name.as_str()
        } else {
            prefix
        };
        let id = base.to_lowercase().replace(' ', "-");
        let vendor = guess_vendor(&files[0]).into();
        Self {
            id,
            label,
            vendor,
            files,
            selected: false,
            channels: Channels::default(),
        }
    }

    fn single(files: Vec<Plugin>) -> Self {
        let name = stem(&files[0].file_name).to_owned();
        Self::new(&name, name.clone(), files)
    }
}

pub fn group_plugins(plugins: Vec<Plugin>) -> Vec<PluginGroup> {
    let mut directories: IndexMap<String, Vec<Plugin>> = IndexMap::new();
    for plugin in plugins {
        let dir = normalized_path(plugin.path.parent().unwrap_or_else(|| Path::new("")));
        directories.entry(dir).or_default().push(plugin);
    }
    let mut groups = Vec::new();
    for mut files in directories.into_values() {
        files.sort_by_cached_key(|file| file.file_name.to_lowercase());
        if files.len() == 1 {
            groups.push(PluginGroup::single(files));
        } else if files.len() > 8 {
            let folder = file_name(files[0].path.parent().unwrap_or_else(|| Path::new("")));
            let folder = if folder.is_empty() {
                "插件".into()
            } else {
                folder
            };
            let label = format!("{folder} ({} 个效果)", files.len());
            groups.push(PluginGroup::new(&folder, label, files));
        } else {
            let mut by_prefix: IndexMap<String, Vec<Plugin>> = IndexMap::new();
            for file in files {
                let prefix = stem(&file.file_name)
                    .split(['_', ' '])
                    .next()
                    .unwrap_or_default();
                by_prefix
                    .entry(prefix.to_lowercase())
                    .or_default()
                    .push(file);
            }
            for (prefix, files) in by_prefix {
                if files.len() == 1 {
                    groups.push(PluginGroup::single(files));
                } else {
                    let label = files[0].file_name.split('_').next().unwrap_or_default();
                    let label = format!("{label} ({} 个效果)", files.len());
                    groups.push(PluginGroup::new(&prefix, label, files));
                }
            }
        }
    }
    groups.sort_by_cached_key(|group| (group.vendor.clone(), group.label.to_lowercase()));
    let mut counts = HashMap::new();
    let mut ids = HashSet::new();
    for group in &mut groups {
        let base = group.id.clone();
        let count = counts.entry(base.clone()).or_insert(0);
        loop {
            *count += 1;
            let id = if *count == 1 {
                base.clone()
            } else {
                format!("{base}-{count}")
            };
            if ids.insert(id.clone()) {
                group.id = id;
                break;
            }
        }
    }
    groups
}

fn guess_vendor(plugin: &Plugin) -> &'static str {
    let path = normalized_path(&plugin.path);
    [
        ("boris", "Boris FX"),
        ("continuum", "Boris FX"),
        ("sapphire", "Sapphire"),
        ("trapcode", "Maxon / Red Giant"),
        ("red giant", "Maxon / Red Giant"),
        ("redgiant", "Maxon / Red Giant"),
        ("universe", "Maxon / Red Giant"),
        ("magic bullet", "Maxon / Red Giant"),
        ("maxon", "Maxon / Red Giant"),
        ("videocopilot", "VideoCopilot"),
        ("video copilot", "VideoCopilot"),
        ("mocha", "Boris FX"),
        ("foundry", "Foundry"),
        ("cineware", "Maxon"),
        ("deep glow", "其它第三方"),
        ("glitchify", "其它第三方"),
    ]
    .into_iter()
    .find_map(|(marker, name)| path.contains(marker).then_some(name))
    .unwrap_or("其它第三方")
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Inventory {
    pub ae_version: String,
    pub ae_root: PathBuf,
    pub groups: Vec<PluginGroup>,
    pub scanned_files: usize,
    pub errors: usize,
}

impl Inventory {
    pub fn scan(install: &AeInstall, include_common: bool) -> Self {
        let mut paths = Vec::new();
        discover_plugins(
            &install.root.join("Support Files").join("Plug-ins"),
            &mut paths,
        );
        if include_common {
            discover_plugins(Path::new(COMMON_MEDIA_CORE), &mut paths);
        }
        let mut seen = HashSet::new();
        let mut plugins: Vec<_> = paths
            .into_iter()
            .filter(|path| seen.insert(normalized_path(path)))
            .map(|path| Plugin::read(&path))
            .collect();
        plugins.sort_by_cached_key(|plugin| plugin.display_name.to_lowercase());
        Self::from_plugins(&install.version, &install.root, plugins)
    }

    pub fn from_plugins(version: &str, root: &Path, plugins: Vec<Plugin>) -> Self {
        let scanned_files = plugins.len();
        let errors = plugins
            .iter()
            .filter(|plugin| !plugin.error.is_empty())
            .count();
        Self {
            ae_version: version.into(),
            ae_root: root.into(),
            groups: group_plugins(plugins),
            scanned_files,
            errors,
        }
    }

    pub fn set_all_channels(&mut self, effect: bool, language: bool) -> usize {
        let channels = Channels { effect, language };
        let mut changed = 0;
        for group in &mut self.groups {
            if group.channels != channels {
                group.channels = channels;
                changed += 1;
            }
        }
        changed
    }

    pub fn select_third_party(&mut self) {
        for group in &mut self.groups {
            if !group.builtin_adobe() {
                group.selected = true;
            }
        }
    }

    pub fn restore_selection(&mut self, path: &Path) -> usize {
        let Some(selection) = File::open(path).ok().and_then(|file| {
            serde_json::from_reader::<_, SavedSelection>(BufReader::new(file)).ok()
        }) else {
            return 0;
        };
        let mut saved: HashMap<_, _> = selection
            .groups
            .into_iter()
            .map(|group| (group.id.clone(), group))
            .collect();
        let mut restored = 0;
        for group in &mut self.groups {
            if let Some(entry) = saved.remove(&group.id) {
                group.selected = entry.selected;
                group.channels = Channels::from_saved(entry.channels);
                restored += 1;
            }
        }
        restored
    }

    pub fn save_selection(&self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut tempfile = NamedTempFile::new_in(parent)?;
        let selection = SavedSelection {
            schema: "aeloc-inventory/1".into(),
            ae_version: self.ae_version.clone(),
            ae_root: self.ae_root.clone(),
            groups: self
                .groups
                .iter()
                .map(|group| SavedGroup {
                    id: group.id.clone(),
                    label: group.label.clone(),
                    vendor: group.vendor.clone(),
                    selected: group.selected,
                    channels: Some(group.channels.saved()),
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut tempfile, &selection)?;
        tempfile.flush()?;
        tempfile.as_file().sync_all()?;
        tempfile.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn discover_plugins(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                discover_plugins(&path, found);
            }
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                PLUGIN_EXTENSIONS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(ext))
            })
        {
            found.push(path);
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SavedSelection {
    #[serde(default)]
    schema: String,
    #[serde(default)]
    ae_version: String,
    #[serde(default)]
    ae_root: PathBuf,
    #[serde(default)]
    groups: Vec<SavedGroup>,
}

#[derive(Serialize, Deserialize)]
struct SavedGroup {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    vendor: String,
    #[serde(default)]
    selected: bool,
    channels: Option<Vec<String>>,
}
