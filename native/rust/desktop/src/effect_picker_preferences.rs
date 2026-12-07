use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::Error;

const FILE: &str = "quick-effects-slint.json";
const HOTKEY: &str = "Ctrl+Alt+Space";

#[derive(Default)]
pub(crate) struct Preferences {
    cached: Option<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    hotkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    favorites_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    english_first: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    theme_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accent_key: Option<String>,
}

impl Preferences {
    pub(crate) fn snapshot(&mut self, root: &Path) -> &Value {
        self.cached.get_or_insert_with(|| Value::Object(read(root)))
    }

    pub(crate) fn refresh(&mut self, root: &Path) -> &Value {
        self.cached.insert(Value::Object(read(root)))
    }

    pub(crate) fn save(&mut self, root: &Path, patch: PreferencesPatch) -> Result<Value, Error> {
        if patch
            .hotkey
            .as_deref()
            .is_some_and(|key| !valid_hotkey(key))
        {
            return Err(Error::Input("快捷键无效，请重新录入。"));
        }
        let patch: Map<String, Value> = serde_json::from_value(serde_json::to_value(patch)?)?;
        self.update(root, |values| values.extend(patch))
    }

    pub(crate) fn toggle_favorite(&mut self, root: &Path, id: &str) -> Result<Value, Error> {
        if id.is_empty() {
            return Err(Error::Input("找不到这个效果"));
        }
        self.update(root, |values| {
            let mut favorites = strings(values.get("favorites"));
            if favorites.iter().any(|effect| effect == id) {
                favorites.retain(|effect| effect != id);
            } else {
                favorites.insert(0, id.into());
            }
            values.insert("favorites".into(), json!(favorites));
        })
    }

    pub(crate) fn record_recent(&mut self, root: &Path, id: &str) -> Result<Value, Error> {
        self.update(root, |values| {
            let mut recent = strings(values.get("recent"));
            recent.retain(|effect| effect != id);
            recent.insert(0, id.into());
            recent.truncate(20);
            values.insert("recent".into(), json!(recent));
        })
    }

    fn update(
        &mut self,
        root: &Path,
        change: impl FnOnce(&mut Map<String, Value>),
    ) -> Result<Value, Error> {
        fs::create_dir_all(root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("quick-effects-slint.json.lock"))?;
        lock.lock()?;
        let mut values = read(root);
        change(&mut values);
        let values = Value::Object(values);
        let mut pending = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut pending, &values)?;
        pending.flush()?;
        pending.as_file().sync_all()?;
        pending
            .persist(root.join(FILE))
            .map_err(|error| error.error)?;
        self.cached = Some(values.clone());
        Ok(values)
    }
}

fn read(root: &Path) -> Map<String, Value> {
    let mut settings = fs::read(root.join(FILE))
        .ok()
        .and_then(|data| serde_json::from_slice::<Map<String, Value>>(&data).ok())
        .unwrap_or_default();
    let legacy = fs::read_to_string(root.join("quick-effects.ini")).unwrap_or_default();
    import_legacy_settings(&mut settings, &legacy);
    for (key, value) in [
        ("hotkey", json!(HOTKEY)),
        ("themeMode", json!("dark")),
        ("accentKey", json!("blue")),
        ("selectedOnly", json!(false)),
        ("favoritesOnly", json!(false)),
        ("englishFirst", json!(false)),
        ("favorites", json!([])),
        ("recent", json!([])),
    ] {
        settings.entry(key).or_insert(value);
    }
    settings
}

fn valid_hotkey(shortcut: &str) -> bool {
    let mut parts = shortcut.rsplit('+');
    let key = parts.next().unwrap_or_default().trim().to_ascii_uppercase();
    let mut modifiers = 0;
    for modifier in parts {
        let flag = match modifier.trim().to_ascii_lowercase().as_str() {
            "ctrl" => 1,
            "alt" => 2,
            "shift" => 4,
            "win" | "meta" => 8,
            _ => return false,
        };
        if modifiers & flag != 0 {
            return false;
        }
        modifiers |= flag;
    }
    matches!(
        key.as_str(),
        "SPACE"
            | "TAB"
            | "ENTER"
            | "RETURN"
            | "BACKSPACE"
            | "INS"
            | "INSERT"
            | "DEL"
            | "DELETE"
            | "HOME"
            | "END"
            | "PGUP"
            | "PAGEUP"
            | "PGDOWN"
            | "PAGEDOWN"
            | "LEFT"
            | "UP"
            | "RIGHT"
            | "DOWN"
    ) || key
        .as_bytes()
        .first()
        .is_some_and(|letter| key.len() == 1 && letter.is_ascii_alphanumeric())
        || key
            .strip_prefix('F')
            .and_then(|number| number.parse::<u16>().ok())
            .is_some_and(|number| (1..=24).contains(&number))
}

fn import_legacy_settings(settings: &mut serde_json::Map<String, Value>, ini: &str) {
    let mut general = true;
    for line in ini.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if line.starts_with('[') {
            general = line == "[General]";
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| general) else {
            continue;
        };
        let key = key.trim();
        if settings.contains_key(key) {
            continue;
        }
        let value = value.trim();
        let parsed = match key {
            "hotkey" if valid_hotkey(value) => json!(value),
            "themeMode" if matches!(value, "dark" | "light" | "system") => json!(value),
            "accentKey"
                if matches!(
                    value,
                    "blue" | "indigo" | "violet" | "teal" | "amber" | "rose" | "slate"
                ) =>
            {
                json!(value)
            }
            "selectedOnly" | "favoritesOnly" | "englishFirst" => json!(value == "true"),
            "favorites" | "recent" => json!(legacy_list(value)),
            _ => continue,
        };
        settings.insert(key.into(), parsed);
    }
}

fn legacy_list(value: &str) -> Vec<String> {
    // QSettings writes multi-item lists as INI tokens and one-item QVariantLists as a QDataStream.
    let single_value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    if let Some(variant) = single_value
        .strip_prefix("@Variant(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return qt_variant_list(variant).unwrap_or_default();
    }
    if matches!(value, "" | "@Invalid()") {
        return Vec::new();
    }
    let mut chars = value.char_indices();
    let mut quoted = false;
    let mut start = 0;
    let mut entries = Vec::new();
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => {
                entries.push(qt_ini_bytes(value[start..offset].trim(), false));
                start = offset + 1;
            }
            _ => {}
        }
    }
    entries.push(qt_ini_bytes(value[start..].trim(), false));
    entries
        .into_iter()
        .filter_map(|entry| String::from_utf8(entry).ok())
        .filter(|entry| !entry.is_empty())
        .map(|mut entry| {
            if entry.starts_with("@@") {
                entry.remove(0);
            }
            entry
        })
        .collect()
}

fn qt_ini_bytes(token: &str, binary: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut chars = token.chars().peekable();
    while let Some(ch) = chars.next() {
        let decoded = match ch {
            '"' => continue,
            '\\' => match chars.next() {
                Some('x') => {
                    let mut code = 0u32;
                    while let Some(hex) = chars.peek().and_then(|ch| ch.to_digit(16)) {
                        chars.next();
                        code = code.saturating_mul(16).saturating_add(hex);
                    }
                    char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
                Some('0') => '\0',
                Some('t') => '\t',
                Some('r') => '\r',
                Some('n') => '\n',
                Some(ch) => ch,
                None => break,
            },
            ch => ch,
        };
        if binary {
            bytes.push(decoded as u8);
        } else {
            bytes.extend_from_slice(decoded.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    bytes
}

fn qt_variant_list(variant: &str) -> Option<Vec<String>> {
    let bytes = qt_ini_bytes(variant, true);
    let mut input = bytes.as_slice();
    let word = |input: &mut &[u8]| -> Option<u32> {
        let (head, rest) = input.split_at_checked(4)?;
        *input = rest;
        Some(u32::from_be_bytes(head.try_into().ok()?))
    };
    if word(&mut input)? != 9 {
        // QVariantList
        return None;
    }
    let count = word(&mut input)?;
    let mut result = Vec::new();
    for _ in 0..count {
        if word(&mut input)? != 10 {
            // QString
            return None;
        }
        let len = word(&mut input)? as usize;
        let (text, rest) = input.split_at_checked(len)?;
        input = rest;
        if len % 2 != 0 {
            return None;
        }
        let text: Vec<_> = text
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        result.push(String::from_utf16(&text).ok()?);
    }
    Some(result)
}

pub(crate) fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
#[test]
fn imports_qt_quick_effects_and_keeps_explicit_slint_settings() {
    let mut settings = serde_json::Map::new();
    settings.insert("selectedOnly".into(), json!(false));
    import_legacy_settings(
        &mut settings,
        r#"[General]
hotkey=Ctrl+Win+F12
themeMode=light
accentKey=teal
selectedOnly=true
favoritesOnly=true
favorites=ADBE Gaussian Blur 2, "厂商,Quoted \"opaque\"", with\\escape, @@prefix
recent=@Variant(\0\0\0\t\0\0\0\x1\0\0\0\n\0\0\0\x18\0\x41\0\x44\0\x42\0\x45\0 \0\x43\0\x43\0 \0J\0\x61\0w\0s)
[Unrelated]
englishFirst=true
"#,
    );
    assert_eq!(
        settings["favorites"],
        json!([
            "ADBE Gaussian Blur 2",
            "厂商,Quoted \"opaque\"",
            r"with\escape",
            "@prefix"
        ])
    );
    assert_eq!(settings["recent"], json!(["ADBE CC Jaws"]));
    assert_eq!(settings["hotkey"], "Ctrl+Win+F12");
    assert_eq!(settings["themeMode"], "light");
    assert_eq!(settings["accentKey"], "teal");
    assert_eq!(settings["selectedOnly"], false);
    assert_eq!(settings["favoritesOnly"], true);
    assert!(!settings.contains_key("englishFirst"));
    settings.insert("favorites".into(), json!([]));
    import_legacy_settings(&mut settings, "[General]\nfavorites=Old Favorite\n");
    assert_eq!(settings["favorites"], json!([]));
    assert!(legacy_list("@Invalid()").is_empty());
    assert_eq!(
        legacy_list("\"Vendor, effect (测试)\""),
        ["Vendor, effect (测试)"]
    );
    assert_eq!(
        legacy_list(r#""@Variant(\0\0\0\t\0\0\0\x1\0\0\0\n\0\0\0\x6\0\x42\0,h7)""#),
        ["B,样"]
    );
}

#[test]
fn records_recent_effects_once_and_caps_the_list() {
    let root = tempfile::tempdir().unwrap();
    let mut preferences = Preferences::default();
    let saved: Vec<_> = (0..20).map(|n| format!("effect-{n}")).collect();
    fs::write(
        root.path().join(FILE),
        json!({"recent":saved,"favorites":["favorite"],"futureField":true}).to_string(),
    )
    .unwrap();

    preferences.record_recent(root.path(), "effect-2").unwrap();
    preferences.record_recent(root.path(), "new").unwrap();
    let mut reopened = Preferences::default();
    let values = reopened.snapshot(root.path());
    let recent = strings(values.get("recent"));

    assert_eq!(recent.len(), 20);
    assert_eq!(recent[..3], ["new", "effect-2", "effect-0"]);
    assert_eq!(recent.iter().filter(|id| *id == "effect-2").count(), 1);
    assert!(!recent.iter().any(|id| id == "effect-19"));
    assert_eq!(values["favorites"], json!(["favorite"]));
    assert_eq!(values["futureField"], true);
}
