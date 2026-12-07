//! Static labels in ScriptUI source and JavaScript referenced by CEP pages.

mod jsx;

use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

const MAX_FILE: usize = 8 * 1024 * 1024;
pub type Translations = BTreeMap<String, String>;
pub type Label = (String, &'static str, usize);
pub type ScriptSite = (
    usize,
    usize,
    String,
    &'static str,
    Option<String>,
    Option<usize>,
);
pub type Resource = (usize, usize, String);
pub type ScriptLabels = (Vec<ScriptSite>, Vec<Resource>, Vec<String>);
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Invalid(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Error::Invalid(message) = self;
        formatter.write_str(message)
    }
}

fn fail<T>(detail: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(detail.into()))
}

fn character_offsets(text: &str, positions: &mut BTreeMap<usize, usize>) {
    let mut previous = 0;
    let mut count = 0;
    for (&offset, position) in positions {
        count += text[previous..offset].chars().count();
        *position = count;
        previous = offset;
    }
}

pub fn script_ui_labels(source: &str) -> Result<ScriptLabels> {
    let (sites, warnings) = jsx::analyse(source)?;
    // Cached reports store Python character indices. Nested ScriptUI resources use
    // indices in the decoded resource string and share a single copy of that string.
    let mut positions = BTreeMap::new();
    let mut resources = BTreeMap::new();
    for site in &sites {
        let offsets = if let Some((outer, text)) = &site.outer {
            positions.insert(outer.start, 0);
            positions.insert(outer.end, 0);
            let count = resources.len();
            let (_, _, _, offsets) = resources
                .entry(outer.start)
                .or_insert_with(|| (count, outer.end, text.clone(), BTreeMap::new()));
            offsets
        } else {
            &mut positions
        };
        offsets.insert(site.span.start, 0);
        offsets.insert(site.span.end, 0);
    }
    character_offsets(source, &mut positions);
    let mut literals = vec![(0, 0, String::new()); resources.len()];
    for (&start, (index, end, text, offsets)) in &mut resources {
        character_offsets(text, offsets);
        literals[*index] = (positions[&start], positions[end], text.to_string());
    }
    let labels = sites
        .into_iter()
        .map(|site| {
            let (index, offsets) = match site.outer {
                Some((outer, _)) => {
                    let (index, _, _, offsets) = &resources[&outer.start];
                    (Some(*index), offsets)
                }
                None => (None, &positions),
            };
            (
                offsets[&site.span.start],
                offsets[&site.span.end],
                site.text,
                site.kind,
                site.control,
                index,
            )
        })
        .collect();
    Ok((labels, literals, warnings))
}

pub fn translate_script_ui(source: &str, words: &Translations) -> Result<String> {
    let (sites, _) = jsx::analyse(source)?;
    jsx::apply(source, &sites, words)
}

pub fn cep_script_labels(source: &str) -> Vec<Label> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b(label|caption|tooltip|helpTip|placeholder|title|textContent|innerText)\s*[:=]\s*("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')"#).unwrap()
    });
    let lines = jsx::Lines::new(source);
    LABEL
        .captures_iter(source)
        .filter_map(|capture| {
            let raw = capture.get(2)?;
            let text = jsx::unquote(raw.as_str()).ok()?;
            let kind = match &capture[1] {
                "tooltip" | "helpTip" | "title" => "tip",
                _ => "text",
            };
            Some((text, kind, lines.number(capture.get(0)?.start())))
        })
        .collect()
}
