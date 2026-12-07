//! Dictionary mapping validation and byte-based cache, ported from
//! `LanguageEngine._map` / `_refresh_mapping`.
//!
//! The cache compares source bytes rather than mtimes because AE settings
//! editors can replace a file while preserving size and timestamp.

use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

pub const SCOPE_KEY: &str = "\u{1f}plugin_scope";
pub const TITLE_KEY: &str = "\u{1f}effect_titles";
pub const SCOPED_FLAG: &str = "\u{1f}scoped_popup_in_payload";

pub type Mapping = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Sources {
    base: Vec<u8>,
    scoped: Option<Vec<u8>>,
}

struct Cache {
    sources: Sources,
    mapping: Mapping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingRefresh {
    pub ready: bool,
    pub changed: bool,
}

#[derive(Debug)]
pub enum MappingError {
    Read(String),
    NotDict,
    InvalidPluginScope,
}

impl fmt::Display for MappingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(detail) => write!(f, "map-read:{detail}"),
            Self::NotDict => f.write_str("not-dict"),
            Self::InvalidPluginScope => f.write_str("invalid-plugin-scope"),
        }
    }
}

impl std::error::Error for MappingError {}

pub struct MappingLoader {
    engine_dict: PathBuf,
    mapping: Mapping,
    map_error: String,
    cache: Option<Cache>,
    parse_count: u64,
}

impl MappingLoader {
    pub fn new(engine_dict: impl Into<PathBuf>) -> Self {
        Self {
            engine_dict: engine_dict.into(),
            mapping: Mapping::new(),
            map_error: String::new(),
            cache: None,
            parse_count: 0,
        }
    }

    pub fn mapping(&self) -> &Mapping {
        &self.mapping
    }

    pub fn map_error(&self) -> &str {
        &self.map_error
    }

    /// Number of JSON documents parsed. Exposed for cache regression tests.
    pub fn parse_count(&self) -> u64 {
        self.parse_count
    }

    /// Reload both source documents. Read/parse failures retain the last good
    /// map and return `ready == false`. A valid empty base document is a real
    /// empty dictionary and is published.
    pub fn refresh(&mut self) -> MappingRefresh {
        let base_path = self.engine_dict.join("extra_overrides.json");
        let base = match fs::read(&base_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.map_error = read_error(&error);
                return MappingRefresh {
                    ready: false,
                    changed: false,
                };
            }
        };
        let scoped = fs::read(self.engine_dict.join("scoped_popup.json")).ok();
        let sources = Sources {
            base: base.clone(),
            scoped: scoped.clone(),
        };
        if let Some(cache) = &self.cache
            && cache.sources == sources
        {
            let changed = cache.mapping != self.mapping;
            self.mapping = cache.mapping.clone();
            self.map_error.clear();
            return MappingRefresh {
                ready: true,
                changed,
            };
        }

        let base_value = match self.parse(&base) {
            Ok(value) => value,
            Err(error) => {
                self.map_error = error.to_string();
                return MappingRefresh {
                    ready: false,
                    changed: false,
                };
            }
        };
        let Some(object) = base_value.as_object() else {
            self.map_error = MappingError::NotDict.to_string();
            return MappingRefresh {
                ready: false,
                changed: false,
            };
        };

        let mut mapping = Mapping::new();
        if let Some(titles) = object.get(TITLE_KEY) {
            let valid_translations = titles["translations"].as_object().is_some_and(|items| {
                items.iter().all(|(key, value)| {
                    !key.is_empty() && value.as_str().is_some_and(|text| !text.is_empty())
                })
            });
            let scope = &titles["scope"];
            let valid_scope = scope.is_null()
                || scope.as_array().is_some_and(|items| {
                    items.iter().all(|item| {
                        item.as_str()
                            .is_some_and(|name| !name.is_empty() && !name.contains('\u{1f}'))
                    })
                });
            if !valid_translations || !valid_scope {
                self.map_error = "invalid-effect-titles".to_owned();
                return MappingRefresh {
                    ready: false,
                    changed: false,
                };
            }
            mapping.insert(TITLE_KEY.to_owned(), titles.clone());
        }
        if let Some(scope) = object.get(SCOPE_KEY) {
            let Some(scope) = scope.as_array() else {
                self.map_error = MappingError::InvalidPluginScope.to_string();
                return MappingRefresh {
                    ready: false,
                    changed: false,
                };
            };
            if scope.iter().any(|name| {
                name.as_str()
                    .is_none_or(|name| name.is_empty() || name.contains('\u{1f}'))
            }) {
                self.map_error = MappingError::InvalidPluginScope.to_string();
                return MappingRefresh {
                    ready: false,
                    changed: false,
                };
            }
            mapping.insert(SCOPE_KEY.to_owned(), Value::Array(scope.clone()));
        }
        for (key, value) in object {
            let Some(value) = value.as_str() else {
                continue;
            };
            if key.is_empty() || value.is_empty() {
                continue;
            }
            let parts: Vec<&str> = key.split('\u{1f}').collect();
            let simple = parts.len() == 1;
            let structured = all_nonempty(&parts)
                && (parts.len() == 3 || (parts.len() == 4 && parts[0] == "param"))
                && value.chars().count() <= 120
                && !has_forbidden(value);
            if simple || structured {
                mapping.insert(key.clone(), Value::String(value.to_owned()));
            }
        }

        let mut cacheable = true;
        if scoped.is_some() && object.get(SCOPED_FLAG) != Some(&Value::Bool(true)) {
            match scoped.as_deref().map(|bytes| self.parse(bytes)) {
                Some(Ok(Value::Object(scoped))) => {
                    for (key, value) in scoped.iter().take(3000) {
                        let Some(value) = value.as_str() else {
                            continue;
                        };
                        let parts: Vec<&str> = key.split('\u{1f}').collect();
                        if parts.len() == 3
                            && all_nonempty(&parts)
                            && !value.is_empty()
                            && value.chars().count() <= 120
                            && !has_forbidden(value)
                        {
                            mapping.insert(key.clone(), Value::String(value.to_owned()));
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => {
                    // This tick can still use the general dictionary. Do not
                    // cache a combined snapshot until the optional document
                    // parses successfully.
                    cacheable = false;
                }
                None => {}
            }
        }

        let changed = mapping != self.mapping;
        self.mapping = mapping;
        self.map_error.clear();
        if cacheable {
            self.cache = Some(Cache {
                sources,
                mapping: self.mapping.clone(),
            });
        }
        MappingRefresh {
            ready: true,
            changed,
        }
    }

    fn parse(&mut self, bytes: &[u8]) -> Result<Value, MappingError> {
        self.parse_count += 1;
        serde_json::from_slice(bytes).map_err(|error| MappingError::Read(short(&error.to_string())))
    }
}

fn all_nonempty(parts: &[&str]) -> bool {
    parts.iter().all(|part| !part.is_empty())
}

fn has_forbidden(value: &str) -> bool {
    value
        .chars()
        .any(|character| matches!(character, '|' | '\n' | '\r' | '\0' | '\u{1f}'))
}

fn read_error(error: &std::io::Error) -> String {
    MappingError::Read(short(&error.to_string())).to_string()
}

fn short(value: &str) -> String {
    value.chars().take(120).collect()
}

pub fn mapping_paths(engine_dict: &Path) -> (PathBuf, PathBuf) {
    (
        engine_dict.join("extra_overrides.json"),
        engine_dict.join("scoped_popup.json"),
    )
}
