use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use aelocalizer_core::inventory::Inventory;
use aelocalizer_dictionary::DictStore;
use aelocalizer_translation::{MenuDefinition, TermContext};
use serde_json::Value;

use crate::{capture, names};

#[derive(Default)]
pub(crate) struct ObservedInputs {
    pub contexts: BTreeMap<String, TermContext>,
    pub menus: Vec<MenuDefinition>,
}

#[derive(PartialEq)]
struct Observation<'a> {
    kind: &'a str,
    effect: &'a str,
    parameter: &'a str,
    en: &'a str,
}

impl<'a> Observation<'a> {
    fn missing_label(row: &'a Value, en: &'a str) -> Option<Self> {
        let kind = row["kind"].as_str()?;
        if !matches!(kind, "param" | "checkbox" | "enum") || row["painted"] != false {
            return None;
        }
        Some(Self {
            kind,
            effect: identity(&row["effect"])?,
            parameter: identity(&row["parameter"])?,
            en,
        })
    }

    fn menu(row: &'a Value, en: &'a str) -> Option<Self> {
        Some(Self {
            kind: "enum",
            effect: identity(&row["effect"])?,
            parameter: identity(&row["parameter"])?,
            en,
        })
    }
}

fn identity(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| {
        !text.trim().is_empty()
            && text.chars().count() <= 256
            && !text.contains(['\0', '\u{1f}', '\n', '\r', '|'])
    })
}

fn label(en: &str) -> Option<&str> {
    let en = en.trim();
    ((2..=120).contains(&en.chars().count())
        && en.bytes().any(|byte| byte.is_ascii_alphabetic())
        && !en.starts_with(['#', '$'])
        && !en.contains(['\0', '\u{1f}', '\n', '\r', '|'])
        && !en.chars().any(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch)))
    .then_some(en)
}

pub(crate) fn contexts(
    inventory: &Inventory,
    store: &DictStore,
    root: &Path,
    capture: &Value,
) -> ObservedInputs {
    let Some(protected) = protected_labels(store, root) else {
        return ObservedInputs::default();
    };
    let mut owners = BTreeMap::new();
    let mut effect_titles = BTreeSet::new();
    for (index, group) in inventory.groups.iter().enumerate() {
        for plugin in &group.files {
            effect_titles.insert(plugin.display_name.trim().to_lowercase());
            for key in &plugin.match_names {
                owners
                    .entry(key.as_str())
                    .and_modify(|owner| {
                        if *owner != Some(index) {
                            *owner = None;
                        }
                    })
                    .or_insert(Some(index));
            }
        }
    }

    // The ordinary dictionary is keyed by English text. Ambiguous or unscoped
    // observations cannot safely become a global translation.
    let mut observed = BTreeMap::new();
    let mut add = |en: &str, candidate| {
        observed
            .entry(en.to_lowercase())
            .and_modify(|earlier| {
                if *earlier != candidate {
                    *earlier = None;
                }
            })
            .or_insert(candidate);
    };
    for row in capture["rows"].as_array().into_iter().flatten() {
        let Some(en) = row["en"].as_str().and_then(label) else {
            continue;
        };
        // The painter also reports unscoped menu diagnostics for scoped paint
        // events. Only the dedicated menu records can establish their owner.
        if row["kind"] != "enum" || Observation::menu(row, en).is_some() {
            add(en, Observation::missing_label(row, en));
        } else if row["painted"] == true {
            add(en, None);
        }
    }

    for row in capture["scopes"].as_array().into_iter().flatten() {
        if let Some(en) = row["en"].as_str().and_then(label) {
            add(en, Observation::menu(row, en));
        }
    }
    let mut definitions = BTreeMap::new();
    for row in capture["popup_definitions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        for en in row["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(label)
        {
            add(en, Observation::menu(row, en));
        }
        let (Some(effect), Some(parameter)) =
            (identity(&row["effect"]), identity(&row["parameter"]))
        else {
            continue;
        };
        let definition = serde_json::from_value::<MenuDefinition>(row.clone())
            .ok()
            .filter(|menu| {
                menu.capacity > 0
                    && menu.options.len() >= 2
                    && menu.options.iter().all(|en| !en.contains(['|', '\0']))
                    && matches!(menu.encoding.as_str(), "gbk" | "mbcs" | "utf8" | "utf-8")
            });
        definitions
            .entry((effect, parameter))
            .and_modify(|previous| {
                if *previous != definition {
                    *previous = None;
                }
            })
            .or_insert(definition);
    }

    let contexts: BTreeMap<String, TermContext> = observed
        .into_iter()
        .filter(|(key, _)| !protected.contains(key) && !effect_titles.contains(key))
        .filter_map(|(_, observation)| {
            let row = observation?;
            let owner = &inventory.groups[(*owners.get(row.effect)?)?];
            if !owner.selected {
                return None;
            }
            if row.kind == "enum" {
                let menu = definitions.get(&(row.effect, row.parameter))?.as_ref()?;
                if !menu.options.iter().any(|en| en.trim() == row.en) {
                    return None;
                }
            }
            Some((
                row.en.into(),
                TermContext {
                    kind: row.kind.into(),
                    plugin: names::suite_of(owner),
                    effect: row.effect.into(),
                    parameter: row.parameter.into(),
                    ..TermContext::default()
                },
            ))
        })
        .collect();
    let menus = contexts
        .values()
        .filter(|context| context.kind == "enum")
        .filter_map(|context| {
            definitions
                .remove(&(context.effect.as_str(), context.parameter.as_str()))
                .flatten()
        })
        .collect();
    ObservedInputs { contexts, menus }
}

pub(crate) fn protected_labels(store: &DictStore, root: &Path) -> Option<BTreeSet<String>> {
    let popup = capture::current_overrides(store, root).ok()?;
    let packaged = names::packaged_effect_names(store).ok()?;
    let scoped = store.auto_scope_entries();
    let protected = store
        .resolve()
        .iter()
        .filter(|(en, row)| {
            row.locked
                || (!row.zh.trim().is_empty()
                    && row.zh.trim().to_lowercase() != en.trim().to_lowercase())
        })
        .map(|(en, _)| en.trim().to_lowercase());
    let scoped = scoped
        .iter()
        .filter(|(_, (zh, locked))| *locked || !zh.is_empty())
        .map(|(key, _)| key)
        .chain(
            popup
                .iter()
                .filter(|(_, zh)| !zh.is_empty())
                .map(|(key, _)| key),
        )
        .filter_map(|key| {
            key.rsplit_once('\u{1f}')
                .map(|(_, en)| en.trim().to_lowercase())
        });
    Some(
        protected
            .chain(scoped)
            .chain(packaged.keys().map(|en| en.trim().to_lowercase()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use aelocalizer_core::inventory::{Plugin, PluginGroup};
    use aelocalizer_dictionary::{AutoKind, AutoRow};
    use serde_json::json;

    use super::*;

    #[test]
    fn only_unique_typed_labels_in_selected_plugin_groups_are_drafted() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let mut store = DictStore::load(&path).unwrap();
        store.upsert_user("locked text", "locked text", Some(true));
        store.upsert_user("Existing Text", "已有译文", Some(false));
        store.save(&path).unwrap();
        store
            .save_auto_batch(
                &path,
                [AutoRow::new(
                    AutoKind::Param,
                    "chosen",
                    "active",
                    "Auto Scoped",
                    "自动译文",
                )],
                "test",
            )
            .unwrap();
        store.set_scoped_popup_overrides(Some(
            [(
                "chosen\u{1f}menu\u{1f}Specialized Text".into(),
                "专属译文".into(),
            )]
            .into_iter()
            .collect(),
        ));

        let group = |id: &str, title: &str, selected, keys: &[&str]| PluginGroup {
            id: id.into(),
            label: title.into(),
            vendor: String::new(),
            selected,
            files: vec![Plugin {
                display_name: title.into(),
                match_names: keys.iter().map(|id| (*id).into()).collect(),
                ..Default::default()
            }],
            channels: Default::default(),
        };
        let inventory = Inventory {
            groups: vec![
                group("one", "Selected Title", true, &["chosen", "duplicate-id"]),
                group(
                    "two",
                    "Unchecked Title",
                    false,
                    &["unchecked", "duplicate-id"],
                ),
            ],
            ..Default::default()
        };
        let row = |effect: &str, parameter: &str, kind: &str, en: &str, painted| {
            json!({
                "effect":effect, "parameter":parameter, "kind":kind, "en":en, "painted":painted,
            })
        };
        let observation = json!({
            "rows": [
                row("chosen", "a", "param", "Strength Value", false),
                row("chosen", "a", "param", "Strength Value", false),
                row("chosen", "b", "checkbox", "Enable Advanced", false),
                row("chosen", "c", "param", "Same Text", false),
                row("unchecked", "c", "param", "same text", false),
                row("chosen", "d", "param", "Two Scopes", false),
                row("chosen", "e", "param", "Two Scopes", false),
                row("chosen", "f", "enum", "Dropdown Only", false),
                row("chosen", "g", "param", "Menu Conflict", false),
                row("chosen", "h", "param", "Locked Text", false),
                row("chosen", "i", "param", "Specialized Text", false),
                row("chosen", "j", "param", "Existing Text", false),
                row("chosen", "active", "param", "Auto Scoped", false),
                row("chosen", "l", "param", "Selected Title", false),
                row("chosen", "packaged", "param", "S_Glow", false),
                row("chosen", "m", "param", "Already Painted", true),
                row("unchecked", "n", "param", "Unchecked Label", false),
                row("duplicate-id", "o", "param", "Ambiguous Owner", false),
                row("Selected Title", "p", "param", "Display Title Is Not An ID", false),
                row("chosen", "", "param", "Scope Missing", false),
            ],
            "popup_definitions": [{"effect":"another", "parameter":"menu", "options":["Menu Conflict","Basic"]}],
            "miss": [{"en":"Only In Untyped List"}]
        });

        let result = contexts(&inventory, &store, folder.path(), &observation).contexts;
        assert_eq!(
            result.keys().map(String::as_str).collect::<Vec<_>>(),
            ["Enable Advanced", "Strength Value"]
        );
        assert_eq!(result["Enable Advanced"].kind, "checkbox");
        assert_eq!(result["Strength Value"].effect, "chosen");
        assert_eq!(result["Strength Value"].parameter, "a");
    }

    #[test]
    fn menus_require_complete_typed_ownership_without_collisions_or_overrides() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = DictStore::default();
        store.upsert_user("Locked Mode", "Locked Mode", Some(true));
        store.set_scoped_popup_overrides(Some(
            [(
                "picked\u{1f}menu\u{1f}Scoped Mode".into(),
                "专属模式".into(),
            )]
            .into_iter()
            .collect(),
        ));
        let groups = [("picked", true), ("other", false)].map(|(id, selected)| PluginGroup {
            id: id.into(),
            label: id.into(),
            vendor: String::new(),
            selected,
            files: vec![Plugin {
                match_names: vec![id.into()],
                ..Default::default()
            }],
            channels: Default::default(),
        });
        let capture = json!({
            "rows": [
                {"en":"Draft Mode","kind":"enum","painted":false},
                {"en":"Painted Mode","kind":"enum","painted":true},
                {"en":"Cross Kind","kind":"param","effect":"picked","parameter":"label","painted":false},
            ],
            "scopes": [
                {"effect":"picked","parameter":"menu","en":"Draft Mode","source":"paint"},
                {"effect":"other","parameter":"unseen-menu","en":"Shared Mode","source":"paint"},
                {"effect":"picked","parameter":"unverified","en":"Paint Only","source":"paint"},
            ],
            "popup_definitions": [
                {"effect":"picked","parameter":"menu","options":[
                    "Draft Mode","Scoped Mode","Locked Mode","Shared Mode","Cross Kind","Painted Mode"
                ],"encoding":"utf8","capacity":120,"display_only":true},
                {"effect":"other","parameter":"peer","options":["Unselected Mode","Shared Mode"],
                 "encoding":"utf8","capacity":30,"display_only":true},
            ],
        });
        let result = contexts(
            &Inventory {
                groups: groups.into(),
                ..Default::default()
            },
            &store,
            folder.path(),
            &capture,
        );
        assert_eq!(
            result
                .contexts
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Draft Mode"]
        );
        assert_eq!(result.contexts["Draft Mode"].kind, "enum");
        assert_eq!(result.contexts["Draft Mode"].effect, "picked");
        assert_eq!(result.contexts["Draft Mode"].parameter, "menu");
    }
}
