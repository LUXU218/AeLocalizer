use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    difflib,
    disasm::{self, Decoded},
    pe::{PeImage, ProfileError, Result, RuntimeFunction, mismatch, sha256_file},
};

pub const DRAW_EXPORT: &[u8] = b"EDB_DrawString";
pub const EDB_SIGNATURE_SHA256: &str =
    "95bb916b50c14d4d653acc81e4f856b20c90557beb3cd5ef2e522607a34e896a";
pub const DRAW_ARG_SLOT: u64 = 0x28;
pub const DRAW_ARG5_SLOT: u64 = 0x20;
fn draw_anchor() -> Vec<u8> {
    hex_bytes(
        "4c24640fb7442456662b44245298c5c857f6c5ca2af0488b03488d542468488bcbff90e8\
         000000488bd8488bd7488d4c2450e8b474e4ff0fbf542452c5e057dbc5e22adac5fa1174\
         2440c744243801000000c74424300000000048895c2428c5fa114424204c8bc7488d5424\
         58488bcee8665ee4ff90488b9424800000004883fa077614488d145502000000488b4c24\
         68ff154c16dc0090488b8c24880000004833cce8730181004c8d9c24a0000000498b5b20\
         498b7328c4c1782873f0498be35fc3cccccccccccccccc48895c241848896c2420565741\
         564881ecb0000000488b0554ca4a014833c448898424a0000000488bfa488bf132db488b\
         02488bcaff500883c09483f8070f872e0100004898488d15a3c056ff8b8c82c440a90048\
         03caffe14533c04533c9ba9f04000048",
    )
}
const ANCHOR_BEFORE: usize = 0x70;
const ANCHOR_AFTER: usize = 0xC0;
const MIN_SCORE: f64 = 0.70;
const MIN_MARGIN: f64 = 0.20;
const MAX_PRE_GAP: usize = 0x30;

const XMM_REGS: [u8; 8] = [0x44, 0x4C, 0x54, 0x5C, 0x64, 0x6C, 0x74, 0x7C];

pub const POPUP_CLASS: &str =
    ".?AV?$TDB_DynamicEnglishDisplayName@V?$TDB_FloatStream@UTDB_ParamPopupStreamTraits@@@@@@";
pub const POPUP_FIELD_OFFSET: u64 = 0x70;
pub const PARADE_CLASS: &str = ".?AVFLT_FCSeqSpec@@";

pub const DVAUI_DRAW_EXPORT: &[u8] =
    b"?Draw@UI_StaticText@controls@dvaui@@SAXAEBVDrawStaticTextParameters@23@PEAVDrawbot@drawbot@3@@Z";
pub const DVAUI_GETTEXT_PREFIX: &[u8] = b"?GetTextString@DrawStaticTextParameters@controls@dvaui@@";
pub const DVAUI_POPUP_DRAW: &[u8] =
    b"?Draw@UI_Popup@controls@dvaui@@SAXAEBVDrawPopupParameters@23@PEAVDrawbot@drawbot@3@@Z";
pub const TEXT_LEN_OFFSET: u64 = 0x10;
pub const TEXT_CAP_OFFSET: u64 = 0x18;
pub const TEXT_INLINE_CAPACITY: u64 = 7;

fn verified_afterfxlib() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        (
            "c9e7748d50ca95c7a0d796d81896783b330a611f66ef4859278c13584e40518b",
            "18.2.0.37",
        ),
        (
            "39da9061545051634f0f1cc8a3917e353c1b6122c142838a947634640884de35",
            "22.6.0.64",
        ),
        (
            "719445d3d82a5e108ba2c3cfe234ff19038e0f95e09c19897b5bfe8cef73c5e3",
            "23.0.0.59",
        ),
        (
            "c3b7da8d8854338133e754cb06072b4377714a4856eded37e01ef5d3517f46b8",
            "24.1.0.78",
        ),
        (
            "88b9f8cf15ac440c318369cb9319f58c6ad46fbed6e4466b9355da3cb2ec7972",
            "25.5.0.4",
        ),
        (
            "e0b699f4d85df5e799d3aba0dfd2e79d5caee20f253b6413037aed253f17e790",
            "26.5.0.89",
        ),
    ])
}

fn verified_dvaui() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        (
            "85f374a85bb04d87f30974e626f51b0e3392cdc2921976a1a25d8eb3a8cb7816",
            "18.2.0.37",
        ),
        (
            "b5f84491f3ac40e7a4dde7bb0d53023d7751af3758d7fb6657373621a64cbcb8",
            "22.6.0.64",
        ),
        (
            "2feacf9acc558cedb2acdc25038ba583ba5077834a8e356d86fda2a7cf1e3141",
            "23.0.0.59",
        ),
        (
            "73b072f4d49ddfcf4512e47fac7c09a282798a9a7f772b673e24e43a0852e929",
            "24.1.0.78",
        ),
        (
            "4483c41bdf3afe4b9d0202d94a61cae5bf4f6e24630a7ef129eea5944dd376d2",
            "25.5.0.4",
        ),
        (
            "7aca3697f789ff65152b13ec5392f05637656dd24d553b15484d68a539dedea8",
            "26.5.0.89",
        ),
    ])
}

fn verified_flt() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        (
            "dc92cf02585508fb579916643adc607d0f963ecffd1aad04ba629ee96198ffda",
            "18.2.0.37",
        ),
        (
            "4ef3515ced17639c582e2d304967c8df129508f9b1b9f78f337beef2033d904a",
            "22.6.0.64",
        ),
        (
            "2a2370db244d70b223ced4bdb3e07ff43d2fdb57c02dc80aefa89baf08dd80eb",
            "23.0.0.59",
        ),
        (
            "ad9c3d0595407e646224d2f17b8ba705b73c356720f5aa7a8ada6e1a14a743f9",
            "24.1.0.78",
        ),
        (
            "02c93a0bd5937f0c77c162e2c7163eb2da910305e92d57812587731b08a29da2",
            "25.5.0.4",
        ),
        (
            "9a1afe7700229cd0bc39dd37a146b1d3871fc84a8e6f991a7ef56390f21378d3",
            "26.5.0.89",
        ),
    ])
}

const KNOWN_POPUP_VT: &[(&str, u64)] = &[(
    "02c93a0bd5937f0c77c162e2c7163eb2da910305e92d57812587731b08a29da2",
    0xCDC10,
)];
const KNOWN_PARADE_VT: &[(&str, u64)] = &[
    (
        "4ef3515ced17639c582e2d304967c8df129508f9b1b9f78f337beef2033d904a",
        0x978F8,
    ),
    (
        "02c93a0bd5937f0c77c162e2c7163eb2da910305e92d57812587731b08a29da2",
        0xC5A70,
    ),
    (
        "9a1afe7700229cd0bc39dd37a146b1d3871fc84a8e6f991a7ef56390f21378d3",
        0xBF110,
    ),
];

const KNOWN_TEXT_OFFSET: &[(&str, i64)] = &[
    ("18.2.0.37", 0xE0),
    ("22.6.0.64", 0xE0),
    ("23.0.0.59", 0x100),
    ("24.1.0.78", 0x100),
    ("25.5.0.4", 0x100),
    ("26.5.0.89", 0x100),
];
const KNOWN_TEXT_STORE: &[(&str, u8)] = &[
    ("18.2.0.37", 0x10),
    ("22.6.0.64", 0x10),
    ("23.0.0.59", 0x10),
    ("24.1.0.78", 0x18),
    ("25.5.0.4", 0x18),
    ("26.5.0.89", 0x18),
];

pub fn known_version(kind: &str, sha: &str) -> String {
    let sha = sha.to_ascii_lowercase();
    let table = match kind {
        "afterfxlib" => verified_afterfxlib(),
        "dvaui" => verified_dvaui(),
        "tdb" => BTreeMap::from([(
            "ef851c3ccbc43da4e0d4899a52baa05a7a71a3cef3a4fdb09abbb0263960ccb5",
            "26.5.0.89",
        )]),
        _ => verified_flt(),
    };
    table.get(sha.as_str()).copied().unwrap_or("").to_owned()
}

pub fn require_verified(
    path: &Path,
    sha: Option<&str>,
    kind: &str,
    allow_unknown: bool,
) -> Result<String> {
    let actual = sha256_file(path).map_err(|error| match error {
        ProfileError::Io { source, .. } => mismatch(format!(
            "cannot read {}: {source}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        )),
        other => other,
    })?;
    let given = sha.unwrap_or("").to_ascii_lowercase();
    if !given.is_empty() && given != actual {
        return Err(mismatch(format!(
            "sha256 mismatch for {}: passed {} actual {}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            &given[..given.len().min(16)],
            &actual[..actual.len().min(16)]
        )));
    }
    let version = known_version(kind, &actual);
    if version.is_empty() && !allow_unknown {
        return Err(ProfileError::Unverified {
            module: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            sha256: actual,
        });
    }
    Ok(actual)
}

pub fn abspath(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| PathBuf::from(path))
        .display()
        .to_string()
}

fn hex_bytes(text: &str) -> Vec<u8> {
    let clean: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    (0..clean.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&clean[index..index + 2], 16).expect("valid hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn round3(value: f64) -> f64 {
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}

struct DrawCalls {
    image: PeImage,
    exports: Vec<(Vec<u8>, u32)>,
    signature: Vec<u8>,
    signature_sha: String,
    target: u32,
    offsets: Vec<usize>,
}

fn edb_draw_calls(path: &Path) -> Result<DrawCalls> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let names: Vec<&(Vec<u8>, u32)> = exports
        .iter()
        .filter(|(name, _)| contains(name, DRAW_EXPORT))
        .collect();
    if names.len() != 1 {
        return Err(mismatch(format!(
            "EDB_DrawString export count={}",
            names.len()
        )));
    }
    let signature = names[0].0.clone();
    let signature_sha = sha256_bytes(&signature);
    if signature_sha != EDB_SIGNATURE_SHA256 {
        return Err(mismatch(format!(
            "EDB_DrawString signature changed ({})",
            &signature_sha[..16]
        )));
    }
    let target = names[0].1;
    let (text, text_rva) = image.text()?;
    if text.is_empty() {
        return Err(mismatch("empty .text"));
    }
    let mut offsets = Vec::new();
    for pos in 0..text.len() {
        if text[pos] != 0xE8 || pos + 5 > text.len() {
            continue;
        }
        let rel = i32::from_le_bytes([text[pos + 1], text[pos + 2], text[pos + 3], text[pos + 4]]);
        if text_rva
            .wrapping_add(pos as u32)
            .wrapping_add(5)
            .wrapping_add(rel as u32)
            == target
        {
            offsets.push(pos);
        }
    }
    Ok(DrawCalls {
        image,
        exports,
        signature,
        signature_sha,
        target,
        offsets,
    })
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start > haystack.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|position| position + start)
}

fn arg5_store(text: &[u8], call_off: usize) -> Option<(usize, Vec<u8>)> {
    let window_start = call_off.saturating_sub(MAX_PRE_GAP);
    let mut best: Option<(usize, Vec<u8>)> = None;
    for reg in XMM_REGS {
        for pattern in [
            vec![0xC5, 0xFA, 0x11, reg, 0x24, 0x20],
            vec![0xF3, 0x0F, 0x11, reg, 0x24, 0x20],
        ] {
            let Some(pos) =
                rfind(&text[window_start..call_off], &pattern).map(|offset| window_start + offset)
            else {
                continue;
            };
            if best.as_ref().is_none_or(|(best_pos, _)| pos > *best_pos) {
                best = Some((pos, pattern));
            }
        }
    }
    best
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .rev()
        .find(|&start| &haystack[start..start + needle.len()] == needle)
}

fn draw_site(text: &[u8], base: u32, offset: usize) -> Result<Value> {
    let Some((pre, pattern)) = arg5_store(text, offset) else {
        return Err(mismatch(format!(
            "arg5 prelude store missing at call {:#x}",
            base as usize + offset
        )));
    };
    let gap = offset - pre;
    if pattern.len() > gap || gap > MAX_PRE_GAP || offset + 13 > text.len() {
        return Err(mismatch(
            "invalid argument store or truncated draw callsite",
        ));
    }
    Ok(json!({
        "pre_rva": base + pre as u32,
        "call_rva": base + offset as u32,
        "ret_rva": base + offset as u32 + 5,
        "pre_bytes": hex(&pattern),
        "call_bytes": hex(&text[offset..offset + 5]),
        "ret_bytes": hex(&text[offset + 5..offset + 13]),
    }))
}

fn get_u32(value: &Value, key: &str) -> u32 {
    value[key].as_u64().expect("u32 field") as u32
}

fn function_index(functions: &[RuntimeFunction], address: u32) -> Option<usize> {
    let index = functions.partition_point(|function| function.start <= address);
    index.checked_sub(1)
}

fn function_start_index(functions: &[RuntimeFunction], address: u32) -> Option<usize> {
    functions
        .binary_search_by_key(&address, |function| function.start)
        .ok()
}

fn popup_function(
    image: &PeImage,
    functions: &[RuntimeFunction],
    start: u32,
) -> Result<Vec<Decoded>> {
    let (code, base) = image.text()?;
    let function = functions
        .iter()
        .find(|function| {
            function.start == start
                && base <= function.start
                && function.start < function.end
                && function.end <= base + code.len() as u32
        })
        .ok_or_else(|| mismatch("popup function boundary unavailable"))?;
    let begin = (function.start - base) as usize;
    let end = (function.end - base) as usize;
    Ok(disasm::decode(&code[begin..end], function.start))
}

fn popup_call_index(body: &[Decoded], target: u32) -> Result<usize> {
    let calls: Vec<usize> = body
        .iter()
        .enumerate()
        .filter(|(_, instruction)| {
            instruction.mnemonic == "call" && instruction.op_str(0) == format!("{:#x}", target)
        })
        .map(|(index, _)| index)
        .collect();
    if calls.len() != 1 {
        return Err(mismatch("popup display callsite unavailable or ambiguous"));
    }
    Ok(calls[0])
}

pub(crate) fn rtti_vt_candidates(image: &PeImage, class_name: &str) -> Vec<u32> {
    let needle = class_name.as_bytes();
    let mut hits = Vec::new();
    let mut start = 0;
    while let Some(pos) = find_bytes(&image.raw, needle, start) {
        start = pos + 1;
        let Ok(name_rva) = image.rva_of_raw(pos) else {
            continue;
        };
        let Some(td_rva) = name_rva.checked_sub(16) else {
            continue;
        };
        if image.u32_rva(td_rva + 12).ok() != Some(0) {
            continue;
        }
        hits.push(td_rva);
    }
    if hits.is_empty() {
        return Vec::new();
    }
    let code_range = image
        .text()
        .map(|(text, base)| (base, base + text.len() as u32))
        .unwrap_or((0, 0));
    let mut vt_candidates = Vec::new();
    let blocks = image.rdata_blocks();
    hits.sort_unstable();
    hits.dedup();
    for td_rva in hits {
        let pattern = td_rva.to_le_bytes();
        for (data, va, _) in &blocks {
            let mut off = 0;
            while let Some(q) = find_bytes(data, &pattern, off) {
                off = q + 1;
                let Some(col_rva) = va
                    .checked_add(q as u32)
                    .and_then(|value| value.checked_sub(12))
                else {
                    continue;
                };
                if col_rva == 0 {
                    continue;
                }
                if image.u32_rva(col_rva).ok() != Some(1)
                    || image.u32_rva(col_rva + 4).ok() != Some(0)
                    || image.u32_rva(col_rva + 8).ok() != Some(0)
                {
                    continue;
                }
                let col_va = image.image_base + col_rva as u64;
                let slot = col_va.to_le_bytes();
                for (data2, va2, _) in &blocks {
                    let mut o2 = 0;
                    while let Some(pos) = find_bytes(data2, &slot, o2) {
                        o2 = pos + 1;
                        let vt_rva = va2.wrapping_add(pos as u32).wrapping_add(8);
                        if let Ok(first) = image.u64_rva(vt_rva) {
                            let first = first.wrapping_sub(image.image_base) as u32;
                            let (lo, hi) = code_range;
                            if lo <= first && first < hi {
                                vt_candidates.push(vt_rva);
                            }
                        }
                    }
                }
            }
        }
    }
    vt_candidates.sort_unstable();
    vt_candidates.dedup();
    vt_candidates
}

fn resolved_vtable(
    path: &Path,
    sha: Option<&str>,
    class_name: &str,
    expected: &[(&str, u64)],
    label: &str,
    allow_unknown: bool,
) -> Result<(String, u32)> {
    let sha = require_verified(path, sha, "flt", allow_unknown)?;
    let image = PeImage::open(path)?;
    let candidates = rtti_vt_candidates(&image, class_name);
    if candidates.is_empty() {
        return Err(mismatch(format!("{label} vtable not resolved (flt)")));
    }
    if let Some((_, value)) = expected.iter().find(|(known, _)| *known == sha) {
        if candidates != [*value as u32] {
            let rendered = candidates
                .iter()
                .map(|value| format!("{value:#x}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(mismatch(format!(
                "{label} vtable self-check failed: [{rendered}] != {value:#x}"
            )));
        }
    } else if candidates.len() > 1 {
        let rendered = candidates
            .iter()
            .map(|value| format!("{value:#x}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(mismatch(format!("{label} vtable ambiguous: [{rendered}]")));
    }
    Ok((sha, candidates[0]))
}

pub fn popup_profile(path: &Path, sha: Option<&str>, allow_unknown: bool) -> Result<Value> {
    let (sha, vt_rva) = resolved_vtable(
        path,
        sha,
        POPUP_CLASS,
        KNOWN_POPUP_VT,
        "popup",
        allow_unknown,
    )?;
    let version = known_version("flt", &sha);
    Ok(json!({
        "kind": "flt",
        "path": abspath(path),
        "sha256": sha,
        "known_version": version,
        "verified_build": !version.is_empty(),
        "vt_rva": vt_rva,
        "class_name": POPUP_CLASS,
        "field_offset": POPUP_FIELD_OFFSET,
    }))
}

pub fn parade_vtable(path: &Path, sha: Option<&str>, allow_unknown: bool) -> Result<Value> {
    let (sha, vt_rva) = resolved_vtable(
        path,
        sha,
        PARADE_CLASS,
        KNOWN_PARADE_VT,
        "parade",
        allow_unknown,
    )?;
    let version = known_version("flt", &sha);
    Ok(json!({
        "kind": "flt",
        "path": abspath(path),
        "sha256": sha,
        "known_version": version,
        "verified_build": !version.is_empty(),
        "vt_rva": vt_rva,
        "class_name": PARADE_CLASS,
    }))
}

pub fn draw_candidate(path: &Path, sha: Option<&str>, allow_unknown: bool) -> Result<Value> {
    let sha = require_verified(path, sha, "afterfxlib", allow_unknown)?;
    let calls = edb_draw_calls(path)?;
    let (text, text_rva) = calls.image.text()?;
    let mut scored: Vec<(f64, usize)> = Vec::new();
    for &pos in &calls.offsets {
        if pos >= ANCHOR_BEFORE && pos + ANCHOR_AFTER <= text.len() {
            let window = &text[pos - ANCHOR_BEFORE..pos + ANCHOR_AFTER];
            scored.push((difflib::ratio(&draw_anchor(), window), pos));
        }
    }
    if scored.is_empty() {
        return Err(mismatch("no direct call EDB_DrawString"));
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.cmp(&a.1))
    });
    let (top_score, top_off) = scored[0];
    let runner = scored.get(1).map(|(score, _)| *score).unwrap_or(0.0);
    if top_score < MIN_SCORE {
        return Err(mismatch(format!(
            "draw callsite not recognized (score={top_score:.3})"
        )));
    }
    let mut site = draw_site(text, text_rva, top_off)?;
    let mut additional_sites = Vec::new();
    let mut draw_family = "single";
    if top_score - runner < MIN_MARGIN {
        let ambiguous = format!("draw callsite ambiguous ({top_score:.3} vs {runner:.3})");
        let close: Vec<usize> = scored
            .iter()
            .filter(|(score, _)| *score >= MIN_SCORE && top_score - *score < MIN_MARGIN)
            .map(|(_, off)| *off)
            .collect();
        if !matches!(close.len(), 2..=4) {
            return Err(mismatch(ambiguous));
        }
        let sites = close
            .iter()
            .map(|off| draw_site(text, text_rva, *off))
            .collect::<Result<Vec<_>>>()?;
        let verified = verified_topic_panes(&calls.image, &calls.exports, &sites)
            .map_err(|error| mismatch(format!("{ambiguous}: {error}")))?;
        site = verified[0].clone();
        additional_sites = verified[1..].to_vec();
        draw_family = if additional_sites.is_empty() {
            "topic-pane-single"
        } else {
            "topic-pane-pair"
        };
    }
    let checkbox_sites = verified_checkbox_label(&calls.image, calls.target, &calls.offsets);
    let version = known_version("afterfxlib", &sha);
    let mut object = site
        .as_object()
        .cloned()
        .ok_or_else(|| mismatch("draw site is not an object"))?;
    object.insert("kind".to_owned(), json!("afterfxlib"));
    object.insert("path".to_owned(), json!(abspath(path)));
    object.insert("sha256".to_owned(), json!(sha));
    object.insert("known_version".to_owned(), json!(version));
    object.insert("verified_build".to_owned(), json!(!version.is_empty()));
    object.insert("signature_sha256".to_owned(), json!(calls.signature_sha));
    object.insert(
        "draw_export".to_owned(),
        json!(String::from_utf8_lossy(&calls.signature).into_owned()),
    );
    object.insert(
        "additional_sites".to_owned(),
        Value::Array(additional_sites),
    );
    object.insert("checkbox_sites".to_owned(), Value::Array(checkbox_sites));
    object.insert("draw_family".to_owned(), json!(draw_family));
    object.insert("arg_slot".to_owned(), json!(DRAW_ARG_SLOT));
    object.insert("arg5_slot".to_owned(), json!(DRAW_ARG5_SLOT));
    object.insert("confidence".to_owned(), json!(round3(top_score)));
    object.insert("runner_up".to_owned(), json!(round3(runner)));
    object.insert("callsites".to_owned(), json!(scored.len()));
    Ok(Value::Object(object))
}

pub fn checkbox_draw_candidate(path: &Path, sha: Option<&str>) -> Result<Value> {
    let sha = require_verified(path, sha, "afterfxlib", true)?;
    let calls = edb_draw_calls(path)?;
    let sites = verified_checkbox_label(&calls.image, calls.target, &calls.offsets);
    if sites.len() != 1 {
        return Err(mismatch(
            "native Effect Controls checkbox draw site is not unique",
        ));
    }
    let site = sites[0]
        .as_object()
        .cloned()
        .ok_or_else(|| mismatch("checkbox site is not an object"))?;
    let mut object = serde_json::Map::new();
    object.insert("kind".to_owned(), json!("afterfxlib_checkbox"));
    object.insert("path".to_owned(), json!(abspath(path)));
    object.insert("sha256".to_owned(), json!(sha));
    object.insert("signature_sha256".to_owned(), json!(calls.signature_sha));
    object.insert(
        "draw_export".to_owned(),
        json!(String::from_utf8_lossy(&calls.signature).into_owned()),
    );
    object.insert("arg_slot".to_owned(), json!(DRAW_ARG_SLOT));
    object.insert("checkbox_sites".to_owned(), Value::Array(sites));
    for (key, value) in site {
        object.insert(key, value);
    }
    Ok(Value::Object(object))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TopicTarget {
    Address(u32),
    PaneGetter,
}

type TopicShape = (Vec<u8>, Vec<(u32, TopicTarget)>, u32, u32);

fn verified_topic_panes(
    image: &PeImage,
    exports: &[(Vec<u8>, u32)],
    sites: &[Value],
) -> Result<Vec<Value>> {
    let functions = image.functions()?;
    let getters: BTreeMap<u32, &str> = [
        (
            b"?GetODataPtr@CTopicPane@@QEAAPEAUOutlineData@@XZ".as_slice(),
            "classic",
        ),
        (
            b"?GetODataPtr@CTopicPaneV2@@QEAAPEAUOutlineData@@XZ".as_slice(),
            "v2",
        ),
    ]
    .into_iter()
    .filter_map(|(name, tag)| exports_rva(exports, name).map(|rva| (rva, tag)))
    .collect();
    let drawing_calls: [&[u8]; 2] = [
        b"?EDB_GetFontFromStyleSheet@@",
        b"?EDB_GetBaselineForCenteredText@@",
    ];
    let by_address: BTreeMap<u32, Vec<u8>> = exports
        .iter()
        .filter(|(name, _)| drawing_calls.iter().any(|prefix| name.starts_with(prefix)))
        .map(|(name, rva)| {
            let prefix = find_bytes(name, b"@@", 0)
                .map(|index| name[..index + 2].to_vec())
                .unwrap_or_else(|| name.clone());
            (*rva, prefix)
        })
        .collect();
    let mut verified = Vec::new();
    let mut shapes: Vec<TopicShape> = Vec::new();
    let mut owners: Vec<&str> = Vec::new();
    for site in sites {
        let call = site["call_rva"].as_u64().unwrap_or(0) as u32;
        let pre = site["pre_rva"].as_u64().unwrap_or(0) as u32;
        let ret = site["ret_rva"].as_u64().unwrap_or(0) as u32;
        let index = function_index(&functions, call)
            .ok_or_else(|| mismatch("draw call outside function table"))?;
        let start = functions[index].start;
        let end = functions[index].end;
        if !(start <= pre && pre < call && call < end && end - start <= 2048) {
            return Err(mismatch("draw call outside a bounded topic-pane function"));
        }
        let raw = image.read_rva(start, (end - start) as usize)?;
        let decoded = disasm::decode(raw, start);
        let mut normalized = raw.to_vec();
        let mut targets: Vec<(u32, TopicTarget)> = Vec::new();
        let mut pane_getters: Vec<&str> = Vec::new();
        let mut helpers: Vec<Vec<u8>> = Vec::new();
        let mut cursor = start;
        let mut instructions = BTreeSet::new();
        let mut stable_stack = true;
        for instruction in &decoded {
            instructions.insert(instruction.address);
            let pos = instruction.address - start;
            cursor = instruction.address + instruction.size;
            if pre <= instruction.address && instruction.address < call {
                stable_stack &=
                    !(instruction.is_call() || instruction.is_jump() || instruction.writes_rsp());
            }
            if instruction.is_call() {
                if let Some(target) = instruction.direct_branch_target() {
                    if instruction.address < pre
                        && let Some(name) = by_address.get(&target)
                    {
                        helpers.push(name.clone());
                    }
                    let marker = if let Some(tag) = getters.get(&target) {
                        pane_getters.push(tag);
                        TopicTarget::PaneGetter
                    } else {
                        TopicTarget::Address(target)
                    };
                    targets.push((pos, marker));
                    let zero_start = instruction.bytes.len().saturating_sub(4);
                    normalized
                        [(pos as usize + zero_start)..(pos as usize + instruction.bytes.len())]
                        .fill(0);
                }
            } else if instruction.is_jump()
                && let Some(target) = instruction.direct_branch_target()
            {
                if !(start <= target && target < end) {
                    return Err(mismatch("topic-pane branch leaves the verified function"));
                }
                let zero_start = instruction.bytes.len().saturating_sub(4);
                normalized[(pos as usize + zero_start)..(pos as usize + instruction.bytes.len())]
                    .fill(0);
            }
            if instruction.instruction.is_ip_rel_memory_operand() {
                let target = instruction.instruction.ip_rel_memory_address() as u32;
                targets.push((pos, TopicTarget::Address(target)));
                let zero_start = instruction.bytes.len().saturating_sub(4);
                normalized[(pos as usize + zero_start)..(pos as usize + instruction.bytes.len())]
                    .fill(0);
            }
        }
        if pane_getters.is_empty() {
            continue;
        }
        let boundary = (pre as usize)
            .checked_sub(start as usize + 5)
            .ok_or_else(|| mismatch("topic-pane evidence or draw instruction boundary missing"))?;
        let expected_helpers: Vec<Vec<u8>> =
            drawing_calls.iter().map(|name| name.to_vec()).collect();
        if cursor != end
            || pane_getters.len() != 1
            || helpers != expected_helpers
            || !stable_stack
            || raw.get(boundary..boundary + 5) != Some(&[0x48, 0x89, 0x5c, 0x24, 0x28])
            || !BTreeSet::from([pre, call, ret]).is_subset(&instructions)
        {
            return Err(mismatch(
                "topic-pane evidence or draw instruction boundary missing",
            ));
        }
        verified.push(site.clone());
        owners.push(pane_getters[0]);
        shapes.push((normalized, targets, call - start, pre - start));
    }
    if verified.is_empty() {
        return Err(mismatch("no candidate calls a verified topic-pane getter"));
    }
    if verified.len() > 1
        && (verified.len() != 2
            || owners.iter().copied().collect::<BTreeSet<_>>() != BTreeSet::from(["classic", "v2"])
            || shapes[0] != shapes[1])
    {
        return Err(mismatch("topic-pane function bodies disagree"));
    }
    Ok(verified)
}

fn exports_rva(exports: &[(Vec<u8>, u32)], name: &[u8]) -> Option<u32> {
    exports
        .iter()
        .find(|(export, _)| export == name)
        .map(|(_, rva)| *rva)
}

fn verified_checkbox_label(image: &PeImage, target: u32, offsets: &[usize]) -> Vec<Value> {
    verified_checkbox_label_inner(image, target, offsets).unwrap_or_default()
}

fn verified_checkbox_label_inner(
    image: &PeImage,
    target: u32,
    offsets: &[usize],
) -> Result<Vec<Value>> {
    let (directory, size) = image.exception_dir;
    if directory == 0 || !(12..=4 * 1024 * 1024).contains(&size) || size % 12 != 0 {
        return Ok(Vec::new());
    }
    let (text, base) = image.text()?;
    let functions = image.functions()?;
    let tables = rtti_vt_candidates(image, ".?AVCECCheckBox@@");
    if tables.len() != 1 {
        return Ok(Vec::new());
    }
    let expected_store = hex_bytes("48895c2428");
    let chained_store = hex_bytes("4c89742428");
    let chained_arguments = [("mov", "r8, rax"), ("mov", "rdx, rdi"), ("mov", "rcx, rsi")];
    let mut leaves: BTreeMap<u32, BTreeMap<u32, Value>> = BTreeMap::new();
    let mut chained_leaves: BTreeMap<u32, BTreeMap<u32, Value>> = BTreeMap::new();
    for &offset in offsets {
        let call = base as usize + offset;
        let Some((pre, pattern)) = arg5_store(text, offset) else {
            continue;
        };
        if pre < 5 {
            continue;
        }
        let text_store = &text[pre - 5..pre];
        if text_store != expected_store && text_store != chained_store {
            continue;
        }
        let mut site = draw_site(text, base, offset)?;
        if let Some(object) = site.as_object_mut() {
            object.insert("arg6_bytes".to_owned(), json!(hex(text_store)));
        }
        let pre_rva = get_u32(&site, "pre_rva");
        let Some(index) = function_index(&functions, call as u32) else {
            continue;
        };
        let start = functions[index].start;
        let end = functions[index].end;
        if !(start <= pre_rva
            && pre_rva < call as u32
            && (call as u32) < end
            && end - start <= 1024)
        {
            continue;
        }
        let Ok(body) = popup_function(image, &functions, start) else {
            continue;
        };
        let ops: BTreeMap<u32, &Decoded> = body
            .iter()
            .map(|instruction| (instruction.address, instruction))
            .collect();
        if !(ops.contains_key(&(pre_rva - 5))
            && ops.contains_key(&pre_rva)
            && ops.contains_key(&(call as u32))
            && ops.contains_key(&(call as u32 + 5)))
        {
            continue;
        }
        let Some(before) = ops.get(&(pre_rva - 5)) else {
            continue;
        };
        let Some(call_op) = ops.get(&(call as u32)) else {
            continue;
        };
        if before.mnemonic != "mov"
            || call_op.mnemonic != "call"
            || call_op.op_str(0) != format!("{target:#x}")
        {
            continue;
        }
        if text_store == chained_store {
            let arguments: Vec<(String, String)> = body
                .iter()
                .filter(|instruction| {
                    pre_rva < instruction.address && instruction.address < call as u32
                })
                .map(|instruction| (instruction.mnemonic.clone(), instruction.op_str_all()))
                .collect();
            let expected: Vec<(String, String)> = chained_arguments
                .iter()
                .map(|(mnemonic, operands)| ((*mnemonic).to_owned(), (*operands).to_owned()))
                .collect();
            let Some(pre_op) = ops.get(&pre_rva) else {
                continue;
            };
            if !matches!(pre_op.mnemonic.as_str(), "movss" | "vmovss") || arguments != expected {
                continue;
            }
            let cleanup: Vec<&Decoded> = body
                .iter()
                .filter(|instruction| instruction.address >= call as u32 + 5)
                .take(4)
                .collect();
            let compare = cleanup
                .iter()
                .position(|instruction| instruction.mnemonic != "mov");
            let Some(compare) = compare else {
                continue;
            };
            if !matches!(compare, 1 | 2) || cleanup.len() <= compare + 1 {
                continue;
            }
            if cleanup[compare].mnemonic != "cmp" {
                continue;
            }
            let compare_text = cleanup[compare].op_str_all();
            let compare_mnemonic = cleanup[compare + 1].mnemonic.as_str();
            let accepted = (compare_text == "qword ptr [r14 + 0x18], 8"
                && compare_mnemonic == "jb")
                || (compare_text == "qword ptr [r14 + 0x18], 7" && compare_mnemonic == "jbe");
            if !accepted {
                continue;
            }
            if let Some(object) = site.as_object_mut() {
                object.insert("pre_bytes".to_owned(), json!(hex(&text[pre..offset])));
            }
            chained_leaves
                .entry(start)
                .or_default()
                .insert(call as u32, site);
            continue;
        }
        let Some(pre_op) = ops.get(&pre_rva) else {
            continue;
        };
        let Some(after_op) = ops.get(&(call as u32 + 5)) else {
            continue;
        };
        if pre + pattern.len() != offset
            || pre_op.mnemonic != "vmovss"
            || after_op.mnemonic != "cmp"
            || after_op.op_str_all() != "qword ptr [rbx + 0x18], 7"
        {
            continue;
        }
        leaves.entry(start).or_default().insert(call as u32, site);
    }
    if leaves.is_empty() && chained_leaves.is_empty() {
        return Ok(Vec::new());
    }
    let mut methods = BTreeSet::new();
    for offset in (0..0x500).step_by(8) {
        let Ok(value) = image.u64_rva(tables[0] + offset) else {
            break;
        };
        let method = value.wrapping_sub(image.image_base) as u32;
        if !(base <= method && method < base + text.len() as u32) {
            break;
        }
        let Some(index) = function_start_index(&functions, method) else {
            continue;
        };
        let end = functions[index].end;
        if method < end && end - method <= 4096 {
            methods.insert(method);
        }
    }
    if !chained_leaves.is_empty() {
        let callers = checkbox_chained_callers(image, &functions, &methods)?;
        if let Some(sites) = resolve_checkbox_callers(
            image,
            &functions,
            tables[0],
            callers,
            &chained_leaves,
            &leaves,
        )? {
            return Ok(sites);
        }
    }
    if leaves.is_empty() {
        return Ok(Vec::new());
    }
    let ordinary = methods.iter().map(|&method| {
        let index = function_start_index(&functions, method).expect("method present");
        (method, functions[index].end, method)
    });
    let callers: Vec<(u32, u32, u32)> = ordinary.collect();
    Ok(resolve_checkbox_callers(
        image,
        &functions,
        tables[0],
        callers,
        &leaves,
        &chained_leaves,
    )?
    .unwrap_or_default())
}

fn checkbox_chained_callers(
    image: &PeImage,
    functions: &[RuntimeFunction],
    methods: &BTreeSet<u32>,
) -> Result<Vec<(u32, u32, u32)>> {
    let by_start: HashMap<u32, RuntimeFunction> = functions
        .iter()
        .map(|function| (function.start, *function))
        .collect();
    let mut parents: BTreeMap<u32, u32> = BTreeMap::new();
    for function in functions {
        if function.unwind == 0 {
            continue;
        }
        let Ok(header) = image.read_rva(function.unwind, 4) else {
            continue;
        };
        if header[0] >> 3 != 4 {
            continue;
        }
        let count = header[2] as u32;
        let tail = function.unwind + 4 + 2 * ((count + 1) & !1);
        let Ok(parent_bytes) = image.read_rva(tail, 12) else {
            continue;
        };
        let parent = RuntimeFunction {
            start: u32::from_le_bytes(parent_bytes[0..4].try_into().unwrap()),
            end: u32::from_le_bytes(parent_bytes[4..8].try_into().unwrap()),
            unwind: u32::from_le_bytes(parent_bytes[8..12].try_into().unwrap()),
        };
        if by_start.get(&parent.start) == Some(&parent) {
            parents.insert(function.start, parent.start);
        }
    }
    let mut out = Vec::new();
    for &first in parents.keys() {
        let mut owner = first;
        for _ in 0..8 {
            let Some(parent) = parents.get(&owner).copied() else {
                break;
            };
            owner = parent;
            if methods.contains(&owner) {
                if let Some(function) = by_start.get(&first) {
                    out.push((first, function.end, owner));
                }
                break;
            }
        }
    }
    Ok(out)
}

fn resolve_checkbox_callers(
    image: &PeImage,
    functions: &[RuntimeFunction],
    vtable_rva: u32,
    callers: impl IntoIterator<Item = (u32, u32, u32)>,
    candidates: &BTreeMap<u32, BTreeMap<u32, Value>>,
    other: &BTreeMap<u32, BTreeMap<u32, Value>>,
) -> Result<Option<Vec<Value>>> {
    let mut matched: BTreeMap<u32, Vec<Value>> = BTreeMap::new();
    for (first, end, owner) in callers {
        if !(first < end && end <= first + 4096) {
            continue;
        }
        let code = image.read_rva(first, (end - first) as usize)?;
        let mut touches = false;
        for (position, window) in code.windows(5).enumerate() {
            if window[0] != 0xE8 {
                continue;
            }
            let rel = i32::from_le_bytes([window[1], window[2], window[3], window[4]]);
            let target = first
                .wrapping_add(position as u32)
                .wrapping_add(5)
                .wrapping_add(rel as u32);
            if candidates.contains_key(&target) {
                touches = true;
                break;
            }
        }
        if !touches {
            continue;
        }
        let Ok(body) = popup_function(image, functions, first) else {
            continue;
        };
        for instruction in body {
            if instruction.mnemonic != "call" || instruction.bytes.first() != Some(&0xE8) {
                continue;
            }
            let Some(target) = instruction.direct_branch_target() else {
                continue;
            };
            if candidates.contains_key(&target) {
                matched.entry(target).or_default().push(json!({
                    "rva": instruction.address,
                    "bytes": hex(&instruction.bytes),
                    "owner_rva": owner,
                }));
            }
        }
    }
    if matched.is_empty() {
        return Ok(None);
    }
    if matched.len() != 1 {
        return Ok(Some(Vec::new()));
    }
    let (function, calls) = matched.into_iter().next().expect("one match");
    let count = candidates.get(&function).map(BTreeMap::len).unwrap_or(0)
        + other.get(&function).map(BTreeMap::len).unwrap_or(0);
    if count != 1 {
        return Ok(Some(Vec::new()));
    }
    let site = candidates
        .get(&function)
        .and_then(|calls| calls.values().next())
        .or_else(|| other.get(&function).and_then(|calls| calls.values().next()));
    let Some(site) = site else {
        return Ok(Some(Vec::new()));
    };
    let mut owners: Vec<u32> = calls
        .iter()
        .filter_map(|call| call["owner_rva"].as_u64().map(|value| value as u32))
        .collect();
    owners.sort_unstable();
    owners.dedup();
    let mut object = site
        .as_object()
        .cloned()
        .ok_or_else(|| mismatch("checkbox site is not an object"))?;
    let owner_values: Vec<Value> = owners
        .iter()
        .map(|&owner| {
            json!({
                "rva": owner,
                "bytes": image
                    .read_rva(owner, 16)
                    .map(hex)
                    .unwrap_or_default(),
            })
        })
        .collect();
    object.insert(
        "checkbox_scope".to_owned(),
        json!({
            "entry_rva": function,
            "entry_bytes": image.read_rva(function, 16).map(hex).unwrap_or_default(),
            "vtable_rva": vtable_rva,
            "owners": owner_values,
            "calls": calls,
        }),
    );
    Ok(Some(vec![Value::Object(object)]))
}

impl Decoded {
    fn op_str_all(&self) -> String {
        let parts: Vec<String> = (0..self.instruction.op_count())
            .map(|index| self.op_str(index))
            .collect();
        parts.join(", ")
    }
}

fn popup_export(exports: &[(Vec<u8>, u32)], prefixes: &[&[u8]]) -> Result<(Vec<u8>, u32)> {
    let mut matches = Vec::new();
    for (name, rva) in exports {
        if prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            matches.push((name.clone(), *rva));
        }
    }
    if matches.len() != 1 {
        return Err(mismatch("popup display export unavailable or ambiguous"));
    }
    Ok(matches.remove(0))
}

fn default_tdb_path(afterfxlib: &Path) -> PathBuf {
    afterfxlib
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("TDB.dll")
}

pub fn popup_path_helpers(path: &Path, tdb_path: Option<&Path>) -> Result<Value> {
    let tdb = PeImage::open(
        tdb_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_tdb_path(path)),
    )?;
    let exports = tdb.exports()?;
    let specs: [(&str, &[u8]); 5] = [
        ("length", b"?GetLength@TDB_StreamIDPath@@QEBAIXZ"),
        (
            "component",
            b"?GetComponent@TDB_StreamIDPath@@QEBAAEBVTDB_StreamID@@I@Z",
        ),
        (
            "match",
            b"?GetMatchName@TDB_StreamID@@QEBAAEBVTDB_MatchName@@XZ",
        ),
        ("name", b"?GetName@TDB_MatchName@@QEBAPEBEXZ"),
        ("dtor", b"??1TDB_StreamIDPath@@UEAA@XZ"),
    ];
    let mut helpers = serde_json::Map::new();
    for (key, prefix) in specs {
        let (name, rva) = popup_export(&exports, &[prefix])?;
        helpers.insert(
            key.to_owned(),
            json!({
                "name": String::from_utf8_lossy(&name).into_owned(),
                "bytes": tdb.read_rva(rva, 12).map(hex).unwrap_or_default(),
            }),
        );
    }
    Ok(Value::Object(helpers))
}

fn classic_stream_path(image: &PeImage, exports: &[(Vec<u8>, u32)]) -> Result<Value> {
    let (path_name, getter) = popup_export(
        exports,
        &[b"?StreamPath@CECStream@@UEAA?AVTDB_StreamIDPath@@XZ"],
    )?;
    let functions = image.functions()?;
    let getter_ops = popup_function(image, &functions, getter)?;
    let first = getter_ops.iter().take(12);
    let last = getter_ops.iter().rev().take(12).collect::<Vec<_>>();
    let mut found = false;
    for instruction in first {
        if instruction.mnemonic != "mov" {
            continue;
        }
        let target = instruction.op_str_all();
        for reg in ["rdi", "rsi"] {
            if target == format!("{reg}, rdx")
                && last
                    .iter()
                    .any(|ret| ret.mnemonic == "mov" && ret.op_str_all() == format!("rax, {reg}"))
            {
                found = true;
            }
        }
    }
    if !found {
        return Err(mismatch("classic stream path return ABI changed"));
    }
    Ok(json!({
        "name": String::from_utf8_lossy(&path_name).into_owned(),
        "bytes": image.read_rva(getter, 32).map(hex).unwrap_or_default(),
    }))
}

/// Resolve the live effect path and pane caption from verified native methods.
///
/// This is the Rust port of Python `build_profile.effect_title_owner_profile`.
/// It derives everything from the installed `AfterFXLib.dll`/`TDB.dll`; no
/// version-family offsets are used.
pub fn effect_title_owner_profile(path: &Path, tdb_path: Option<&Path>) -> Result<Value> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let path_reader = classic_stream_path(&image, &exports)?;
    let base_tables = rtti_vt_candidates(&image, ".?AVCECStream@@");
    let title_tables = rtti_vt_candidates(&image, ".?AVCECTitle@@");
    if base_tables.len() != 1 || title_tables.len() != 1 {
        return Err(mismatch("effect title class layout unavailable"));
    }
    let base_table = base_tables[0];
    let table = title_tables[0];
    let (text, base) = image.text()?;
    let getter_name = path_reader["name"]
        .as_str()
        .ok_or_else(|| mismatch("effect title path name missing"))?;
    let (_, getter) = popup_export(&exports, &[getter_name.as_bytes()])?;
    let functions = image.functions()?;
    let mut slots = Vec::new();
    for slot in (0..0x1000).step_by(8) {
        let method = image
            .u64_rva(base_table + slot)?
            .wrapping_sub(image.image_base) as u32;
        if !(base..base + text.len() as u32).contains(&method) {
            break;
        }
        if method == getter {
            slots.push(slot);
        }
    }
    if slots.len() != 1 {
        return Err(mismatch("effect title path slot unavailable or ambiguous"));
    }
    let slot = slots[0];
    let override_rva = image.u64_rva(table + slot)?.wrapping_sub(image.image_base) as u32;
    let body = popup_function(&image, &functions, override_rva)?;
    let first_ok = body
        .iter()
        .take(12)
        .any(|instruction| instruction.mnemonic == "mov" && instruction.op_str_all() == "rsi, rdx");
    let last_ok =
        body.iter().rev().take(12).any(|instruction| {
            instruction.mnemonic == "mov" && instruction.op_str_all() == "rax, rsi"
        });
    if !first_ok || !last_ok {
        return Err(mismatch("effect title path return ABI changed"));
    }
    let helpers = popup_path_helpers(path, tdb_path)?;
    if helpers["length"]["bytes"].as_str() != Some("488bc1488b4910482b480848") {
        return Err(mismatch("effect title path bounds layout changed"));
    }
    Ok(json!({
        "table": table,
        "path_slot": slot,
        "path_rva": override_rva,
        "path_bytes": hex(image.read_rva(override_rva, 32)?),
        "helpers": helpers,
        "caption": effect_title_caption_layout(&image, &exports)?,
    }))
}

fn effect_title_caption_layout(image: &PeImage, exports: &[(Vec<u8>, u32)]) -> Result<Value> {
    let (_, getter) = popup_export(exports, &[b"?GetName@CTopicPane@@"])?;
    let (_, setter) = popup_export(exports, &[b"?SetName@CTopicPane@@"])?;
    let get_code = image.read_rva(getter, 38)?;
    // 40 53 48 83 EC <stack> 48 8B 49 <topic> 48 8B DA E8 <rel32>
    // 48 8B D0 48 8B CB E8 <rel32> 48 8B C3 48 83 C4 <stack> 5B C3
    let prefix = [0x40, 0x53, 0x48, 0x83, 0xEC];
    if get_code.get(..5) != Some(prefix.as_slice()) {
        return Err(mismatch("effect title getter prologue changed"));
    }
    let stack = get_code[5];
    if !matches!(stack, 0x20 | 0x30)
        || get_code.get(6..9) != Some(&[0x48, 0x8B, 0x49])
        || get_code.get(10..13) != Some(&[0x48, 0x8B, 0xDA])
        || get_code.get(13) != Some(&0xE8)
        || get_code.get(18..25) != Some(&[0x48, 0x8B, 0xD0, 0x48, 0x8B, 0xCB, 0xE8])
        || get_code.get(29..32) != Some(&[0x48, 0x8B, 0xC3])
        || get_code.get(32..35) != Some(&[0x48, 0x83, 0xC4])
        || get_code.get(35) != Some(&stack)
        || get_code.get(36..38) != Some(&[0x5B, 0xC3])
    {
        return Err(mismatch("effect title getter ABI changed"));
    }
    let topic_offset = get_code[9];
    let set_code = image.read_rva(setter, 9)?;
    let expected_set = [0x48, 0x83, 0xEC, 0x28, 0x48, 0x8B, 0x49, topic_offset, 0xE8];
    if set_code != expected_set {
        return Err(mismatch(
            "effect title getter and setter no longer share a topic layout",
        ));
    }
    let rel = i32::from_le_bytes(
        get_code[14..18]
            .try_into()
            .expect("checked getter displacement"),
    );
    let reference_rva = (getter as i64 + 18 + rel as i64) as u32;
    let reference = image.read_rva(reference_rva, 5)?;
    if reference.get(..3) != Some(&[0x48, 0x8D, 0x41]) || reference.get(4) != Some(&0xC3) {
        return Err(mismatch("effect title string reference ABI changed"));
    }
    let string_offset = reference[3];
    Ok(json!({
        "topic_offset": topic_offset,
        "string_offset": string_offset,
        "getter_bytes": hex(get_code),
        "setter_bytes": hex(set_code),
        "reference_rva": reference_rva,
        "reference_bytes": hex(reference),
    }))
}

pub fn classic_text_profile(path: &Path, sites: &[Value]) -> Result<Value> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let path_reader = classic_stream_path(&image, &exports)?;
    let tables = rtti_vt_candidates(&image, ".?AVCECStream@@");
    if tables.len() != 1 {
        return Err(mismatch("classic stream name owner ambiguous"));
    }
    let (text, base) = image.text()?;
    let mut methods = BTreeSet::new();
    for offset in (0..0x500).step_by(8) {
        let Ok(value) = image.u64_rva(tables[0] + offset) else {
            break;
        };
        let rva = value.wrapping_sub(image.image_base) as u32;
        if !(base <= rva && rva < base + text.len() as u32) {
            break;
        }
        methods.insert(rva);
    }
    let functions = image.functions()?;
    let mut owners = serde_json::Map::new();
    for site in sites {
        let Some(call) = site["call_rva"].as_u64().map(|value| value as u32) else {
            continue;
        };
        let Some(index) = function_index(&functions, call) else {
            continue;
        };
        let start = functions[index].start;
        let end = functions[index].end;
        let Some(pre) = site["pre_rva"].as_u64().map(|value| value as u32) else {
            continue;
        };
        if methods.contains(&start) && start < pre && pre < call && call < end {
            owners.insert(
                call.to_string(),
                json!({
                    "rva": start,
                    "bytes": image.read_rva(start, 16).map(hex).unwrap_or_default(),
                }),
            );
        }
    }
    Ok(json!({
        "path": path_reader,
        "helpers": popup_path_helpers(path, None)?,
        "owners": owners,
    }))
}

fn virtual_methods(image: &PeImage, class_name: &str) -> Result<(u32, Vec<u32>)> {
    let tables = rtti_vt_candidates(image, class_name);
    if tables.len() != 1 {
        return Err(mismatch("classic popup vtable unavailable or ambiguous"));
    }
    let (text, base) = image.text()?;
    let mut methods = Vec::new();
    for offset in (0..0x500).step_by(8) {
        let Ok(value) = image.u64_rva(tables[0] + offset) else {
            break;
        };
        let method = value.wrapping_sub(image.image_base) as u32;
        if !(base <= method && method < base + text.len() as u32) {
            break;
        }
        methods.push(method);
    }
    Ok((tables[0], methods))
}

pub fn classic_popup_paint_profile(path: &Path) -> Result<Value> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let (owner_name, owner) = popup_export(
        &exports,
        &[b"?Draw@CECStream@@UEAAXPEAVDrawbot@drawbot@dvaui@@@Z"],
    )?;
    let path_reader = classic_stream_path(&image, &exports)?;
    let (text, base) = image.text()?;
    let (owner_table, owner_methods) = virtual_methods(&image, ".?AVCECPopup@@")?;
    if !owner_methods.contains(&owner) {
        return Err(mismatch("classic popup no longer uses CECStream::Draw"));
    }
    let slots: Vec<u32> = image
        .imports()?
        .into_iter()
        .filter(|(dll, name, _)| dll == "dvaui.dll" && name.as_bytes() == DVAUI_POPUP_DRAW)
        .map(|(_, _, slot)| slot)
        .collect();
    if slots.len() != 1 {
        return Err(mismatch(
            "classic popup paint import unavailable or ambiguous",
        ));
    }
    let functions = image.functions()?;
    let starts: Vec<u32> = functions.iter().map(|function| function.start).collect();
    let (_, control_methods) = virtual_methods(&image, ".?AVCPopupControl@@")?;
    let method_set: BTreeSet<u32> = control_methods
        .into_iter()
        .filter(|method| starts.binary_search(method).is_ok())
        .collect();
    let mut control_targets = BTreeSet::new();
    for method in &method_set {
        let Ok(body) = popup_function(&image, &functions, *method) else {
            continue;
        };
        for instruction in body {
            if instruction.mnemonic == "call"
                && instruction.bytes.first() == Some(&0xE8)
                && let Some(target) = instruction.direct_branch_target()
            {
                control_targets.insert(target);
            }
        }
    }
    let mut sites: Vec<Decoded> = Vec::new();
    for position in 0..text.len().saturating_sub(6) {
        if text[position] != 0xFF || text[position + 1] != 0x15 {
            continue;
        }
        let rel = i32::from_le_bytes([
            text[position + 2],
            text[position + 3],
            text[position + 4],
            text[position + 5],
        ]);
        let after = base.wrapping_add(position as u32).wrapping_add(6);
        if after.wrapping_add(rel as u32) != slots[0] {
            continue;
        }
        let Some(index) = function_index(&functions, after.wrapping_sub(1)) else {
            continue;
        };
        let start = functions[index].start;
        let end = functions[index].end;
        if after > end || !control_targets.contains(&start) {
            continue;
        }
        let body = match popup_function(&image, &functions, start) {
            Ok(body) => body,
            Err(_) => continue,
        };
        let original = &text[position..position + 6];
        for instruction in body {
            if instruction.address + instruction.size == after
                && instruction.mnemonic == "call"
                && instruction.bytes == original
            {
                sites.push(instruction);
            }
        }
    }
    if sites.len() != 1 {
        return Err(mismatch(
            "classic popup paint callsite unavailable or ambiguous",
        ));
    }
    let site = &sites[0];
    Ok(json!({
        "owner": {
            "name": String::from_utf8_lossy(&owner_name).into_owned(),
            "bytes": image.read_rva(owner, 16).map(hex).unwrap_or_default(),
        },
        "owner_vtable": owner_table,
        "path": path_reader,
        "helpers": popup_path_helpers(path, None)?,
        "draw": String::from_utf8_lossy(DVAUI_POPUP_DRAW).into_owned(),
        "call_rva": site.address,
        "call_bytes": hex(&site.bytes),
    }))
}

pub fn popup_draw_profile(
    path: &Path,
    sha: Option<&str>,
    allow_unknown: bool,
    scoped: bool,
) -> Result<Value> {
    let sha = require_verified(path, sha, "dvaui", allow_unknown)?;
    let version = known_version("dvaui", &sha);
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let getters: Vec<&(Vec<u8>, u32)> = exports
        .iter()
        .filter(|(name, _)| {
            name.starts_with(
                b"?GetString@DrawPopupParameters@controls@dvaui@@QEBAAEBV?$basic_string@_W",
            )
        })
        .collect();
    let draws = [
        DVAUI_POPUP_DRAW,
        b"?Draw@UI_PopupButton@controls@dvaui@@SAXAEBVDrawPopupParameters@23@PEAVDrawbot@drawbot@3@@Z",
    ];
    if getters.len() != 1
        || draws
            .iter()
            .any(|name| !exports.iter().any(|(export, _)| export == name))
    {
        return Err(mismatch("popup paint exports unavailable or ambiguous"));
    }
    let (text, base) = image.text()?;
    let code_at = |name: &[u8], size: usize| -> Result<Vec<u8>> {
        let rva = exports
            .iter()
            .find(|(export, _)| export == name)
            .map(|(_, rva)| *rva)
            .ok_or_else(|| mismatch("popup paint export outside .text"))?;
        let pos =
            rva.checked_sub(base)
                .ok_or_else(|| mismatch("popup paint export outside .text"))? as usize;
        text.get(pos..pos + size)
            .map(|bytes| bytes.to_vec())
            .ok_or_else(|| mismatch("popup paint export outside .text"))
    };
    let getter = &getters[0].0;
    let pro = code_at(getter, 8)?;
    if pro.get(0..3) != Some(&[0x48, 0x8d, 0x81]) || pro.get(7) != Some(&0xc3) {
        return Err(mismatch("popup GetString getter shape changed"));
    }
    let offset = i32::from_le_bytes([pro[3], pro[4], pro[5], pro[6]]);
    let known: &[(&str, i32)] = &[
        ("18.2.0.37", 0x158),
        ("22.6.0.64", 0x1a0),
        ("23.0.0.59", 0x1c0),
        ("24.1.0.78", 0x1c0),
        ("25.5.0.4", 0x178),
        ("26.5.0.89", 0x180),
    ];
    if offset <= 0
        || offset > 0x1000
        || offset % 8 != 0
        || known
            .iter()
            .find(|(known, _)| *known == version)
            .is_some_and(|(_, expected)| *expected != offset)
    {
        return Err(mismatch("popup paint wstring offset mismatch"));
    }
    let mut draw_bytes = serde_json::Map::new();
    for draw in draws {
        draw_bytes.insert(
            String::from_utf8_lossy(draw).into_owned(),
            json!(hex(&code_at(draw, 12)?)),
        );
    }
    let mut profile = serde_json::Map::new();
    profile.insert("kind".to_owned(), json!("dvaui_popup_paint"));
    profile.insert("module".to_owned(), json!("dvaui.dll"));
    profile.insert("path".to_owned(), json!(abspath(path)));
    profile.insert("sha256".to_owned(), json!(sha));
    profile.insert("known_version".to_owned(), json!(version));
    profile.insert(
        "verified_build".to_owned(),
        json!(!known_version("dvaui", &sha).is_empty()),
    );
    profile.insert("text_offset".to_owned(), json!(offset));
    profile.insert("len_offset".to_owned(), json!(TEXT_LEN_OFFSET));
    profile.insert("cap_offset".to_owned(), json!(TEXT_CAP_OFFSET));
    profile.insert("inline_capacity".to_owned(), json!(TEXT_INLINE_CAPACITY));
    profile.insert(
        "draw_exports".to_owned(),
        json!(
            draws
                .iter()
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect::<Vec<_>>()
        ),
    );
    profile.insert("draw_bytes".to_owned(), Value::Object(draw_bytes));
    profile.insert(
        "gettext_export".to_owned(),
        json!(String::from_utf8_lossy(getter).into_owned()),
    );
    if scoped {
        let mut sources = Vec::new();
        let pairs: [(&[u8], &[u8]); 2] = [(b"UI_Popup", draws[0]), (b"UI_PopupButton", draws[1])];
        for (name, draw) in pairs {
            let prefix = [b"?UI_Draw@".as_slice(), name, b"@"].concat();
            let matches: Vec<&(Vec<u8>, u32)> = exports
                .iter()
                .filter(|(export, _)| export.starts_with(&prefix))
                .collect();
            if matches.len() != 1 {
                return Err(mismatch(
                    "classic popup paint source unavailable or ambiguous",
                ));
            }
            let source = &matches[0].0;
            let source_rva = matches[0].1;
            let functions = image.functions()?;
            let body = popup_function(&image, &functions, source_rva)?;
            let draw_rva = exports
                .iter()
                .find(|(export, _)| export == draw)
                .map(|(_, rva)| *rva)
                .ok_or_else(|| mismatch("popup draw export missing"))?;
            let call = popup_call_index(&body, draw_rva)?;
            let return_offset = body[call].address + body[call].size - source_rva;
            sources.push(json!({
                "name": String::from_utf8_lossy(source).into_owned(),
                "bytes": hex(&code_at(source, 12)?),
                "return_offset": return_offset,
            }));
        }
        profile.insert("supplemental".to_owned(), json!(true));
        profile.insert("paint_sources".to_owned(), Value::Array(sources));
    }
    Ok(Value::Object(profile))
}

pub fn popup_label_profile(path: &Path) -> Result<Value> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let (scope_name, scope) = popup_export(
        &exports,
        &[
            b"?RebuildPopupParamMenu@CLayer@@QEAAXAEBVTDB_StreamIDPath@@_NAEAVUI_MenuSpec@@",
            b"?RebuildPopupParamMenu@CLayer@@QEBA?AVUI_MenuSpec@@AEBVTDB_StreamIDPath@@",
        ],
    )?;
    let path_arg = if contains(&scope_name, b"@@QEAAX") {
        1
    } else {
        2
    };
    let (_, leaf) = popup_export(
        &exports,
        &[
            b"?MakePopupData@CLayer@@AEBA?AVUI_MenuSpec@@AEBUPF_ParamDef@@",
            b"?GetPopupData@CLayer@@AEAAXAEBUPF_ParamDef@@AEAVUI_MenuSpec@@",
        ],
    )?;
    let (_, getter) = popup_export(&exports, &[b"?GetPopupItemString@CLayer@"])?;
    let functions = image.functions()?;
    let code = popup_function(&image, &functions, leaf)?;
    let mut calls = Vec::new();
    let mut label_local = String::new();
    for (index, instruction) in code.iter().enumerate() {
        if instruction.mnemonic != "call" {
            continue;
        }
        if instruction.op_str(0) == format!("{getter:#x}") {
            label_local.clear();
            let start = index.saturating_sub(12).max(1);
            for m in start..index {
                let store = &code[m];
                let load = &code[m - 1];
                if store.mnemonic == "mov"
                    && store.op_str_all().starts_with("qword ptr [rsp + 0x20], ")
                {
                    let register = store
                        .op_str_all()
                        .rsplit(", ")
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    if load.mnemonic == "lea"
                        && load.op_str_all().starts_with(&format!("{register}, ["))
                    {
                        label_local = load
                            .op_str_all()
                            .split_once(", ")
                            .map(|(_, value)| value.to_owned())
                            .unwrap_or_default();
                    }
                }
            }
            continue;
        }
        if !label_local.is_empty() && instruction.bytes.starts_with(&[0xFF, 0x15]) && index >= 2 {
            let args = &code[index - 2..index];
            if args.len() == 2
                && args[0].mnemonic == "lea"
                && args[1].mnemonic == "lea"
                && args[0].op_str_all() == format!("rdx, {label_local}")
                && args[1].op_str_all().starts_with("rcx, [")
            {
                calls.push(instruction.clone());
            }
            label_local.clear();
        }
    }
    if calls.len() != 1 {
        return Err(mismatch("popup label conversion unavailable or ambiguous"));
    }
    let call = &calls[0];
    let after = call.address + call.size;
    let mut profile = serde_json::Map::new();
    profile.insert("scope_rva".to_owned(), json!(scope));
    profile.insert(
        "scope_bytes".to_owned(),
        json!(image.read_rva(scope, 12).map(hex).unwrap_or_default()),
    );
    profile.insert("path_arg".to_owned(), json!(path_arg));
    profile.insert("helpers".to_owned(), popup_path_helpers(path, None)?);
    profile.insert("call_rva".to_owned(), json!(call.address));
    profile.insert("call_bytes".to_owned(), json!(hex(&call.bytes)));
    profile.insert("ret_rva".to_owned(), json!(after));
    profile.insert(
        "ret_bytes".to_owned(),
        json!(image.read_rva(after, 8).map(hex).unwrap_or_default()),
    );
    if let Ok(scopes) = popup_stream_scopes(&image, &exports, leaf, path)
        && !scopes.is_null()
    {
        profile.insert("stream_scopes".to_owned(), scopes);
    }
    Ok(Value::Object(profile))
}

fn popup_stream_scopes(
    image: &PeImage,
    exports: &[(Vec<u8>, u32)],
    leaf: u32,
    path: &Path,
) -> Result<Value> {
    let tdb = PeImage::open(default_tdb_path(path))?;
    let tdb_exports = tdb.exports()?;
    let mut accessors = serde_json::Map::new();
    for (key, symbols, code) in [
        (
            "match",
            &[b"?GetMatchName@TDB_StreamBase@@QEBAAEBVTDB_MatchName@@XZ".as_slice()][..],
            "488d4108c3",
        ),
        (
            "parent",
            &[
                b"?GetParent@TDB_StreamBase@@QEBAPEBVTDB_StreamGroup@@XZ".as_slice(),
                b"?GetParent@TDB_StreamBase@@QEBAPEAVTDB_StreamGroup@@XZ".as_slice(),
            ][..],
            "488b4120c3",
        ),
    ] {
        let (name, rva) = popup_export(&tdb_exports, symbols)?;
        if tdb.read_rva(rva, 5).map(hex).unwrap_or_default() != code {
            return Err(mismatch("popup stream owner layout changed"));
        }
        accessors.insert(
            key.to_owned(),
            json!({"name": String::from_utf8_lossy(&name).into_owned(), "bytes": code}),
        );
    }
    let functions = image.functions()?;
    let mut builders = Vec::new();
    for (symbol, argument, moved) in [
        (
            b"?BuildParamPopup@CLayer@@QEBAGAEBVTDB_Stream@@_NPEAVOS_Menu@utility@dvaui@@1@Z"
                .as_slice(),
            1,
            "rcx, rdx",
        ),
        (
            b"?MakePopupData@CLayer@@QEBA?AVUI_MenuSpec@@AEBVTDB_Stream@@_N1@Z".as_slice(),
            2,
            "rcx, r8",
        ),
    ] {
        let (_, rva) = match popup_export(exports, &[symbol]) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Ok(body) = popup_function(image, &functions, rva) else {
            continue;
        };
        let Ok(index) = popup_call_index(&body, leaf) else {
            continue;
        };
        if !body[..index]
            .iter()
            .any(|instruction| instruction.mnemonic == "mov" && instruction.op_str_all() == moved)
        {
            continue;
        }
        let site = &body[index];
        builders.push(json!({
            "rva": rva,
            "bytes": image.read_rva(rva, 16).map(hex).unwrap_or_default(),
            "argument": argument,
            "call_rva": site.address,
            "call_bytes": hex(&site.bytes),
        }));
    }
    legacy_popup_stream_scopes(image, exports, &functions, leaf, &mut builders);
    if builders.is_empty() {
        return Ok(Value::Null);
    }
    Ok(json!({"accessors": accessors, "builders": builders}))
}

fn legacy_popup_stream_scopes(
    image: &PeImage,
    exports: &[(Vec<u8>, u32)],
    functions: &[RuntimeFunction],
    leaf: u32,
    builders: &mut Vec<Value>,
) {
    let Ok(imports) = image.imports() else {
        return;
    };
    let slots: Vec<_> = imports
        .iter()
        .filter(|(dll, name, _)| {
            dll == "tdb.dll" && name == "?GetParamDef@TDB_StreamBase@@QEAAPEAUPF_ParamDef@@XZ"
        })
        .map(|(_, _, slot)| *slot)
        .collect();
    let [param_def_slot] = slots.as_slice() else {
        return;
    };

    let param_builder = popup_export(
        exports,
        &[b"?BuildParamPopup@CLayer@@QEAAGAEBUPF_ParamDef@@_NPEAVOS_Menu@utility@dvaui@@"],
    )
    .ok()
    .map(|(_, rva)| rva)
    .filter(|rva| {
        popup_function(image, functions, *rva)
            .is_ok_and(|body| popup_call_index(&body, leaf).is_ok())
    });

    // The legacy CLayer stream overloads obtain the parameter definition and
    // tail-call the menu builder. Only the entry still has the owning stream.
    for (symbol, target) in [
        (
            b"?BuildParamPopup@CLayer@@QEAAGQEAVTDB_Stream@@_NPEAVOS_Menu@utility@dvaui@@"
                .as_slice(),
            param_builder,
        ),
        (
            b"?GetPopupData@CLayer@@QEAAXQEAVTDB_Stream@@AEAVUI_MenuSpec@@".as_slice(),
            Some(leaf),
        ),
    ] {
        let (Some(target), Ok((_, rva))) = (target, popup_export(exports, &[symbol])) else {
            continue;
        };
        let Ok(body) = popup_function(image, functions, rva) else {
            continue;
        };
        let Some(transfer) = body.last().filter(|instruction| {
            instruction.bytes.starts_with(&[0xe9])
                && instruction.direct_branch_target() == Some(target)
        }) else {
            continue;
        };
        let verified = body.windows(3).any(|window| {
            window[0].bytes == [0x48, 0x8b, 0xca]
                && window[1..].iter().any(|instruction| {
                    instruction.bytes.starts_with(&[0xff, 0x15])
                        && instruction.instruction.ip_rel_memory_address()
                            == u64::from(*param_def_slot)
                })
        });
        if verified {
            builders.push(json!({
                "rva": rva,
                "bytes": image.read_rva(rva, 16).map(hex).unwrap_or_default(),
                "argument": 1,
                "call_rva": transfer.address,
                "call_bytes": hex(&transfer.bytes),
            }));
        }
    }
}

fn known_text_offset(version: &str) -> Option<i64> {
    KNOWN_TEXT_OFFSET
        .iter()
        .find(|(known, _)| *known == version)
        .map(|(_, value)| *value)
}
fn known_text_store(version: &str) -> Option<u8> {
    KNOWN_TEXT_STORE
        .iter()
        .find(|(known, _)| *known == version)
        .map(|(_, value)| *value)
}

pub fn text_draw_profile(path: &Path, sha: Option<&str>, allow_unknown: bool) -> Result<Value> {
    let sha = require_verified(path, sha, "dvaui", allow_unknown)?;
    let version = known_version("dvaui", &sha);
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let source_draw = b"?UI_Draw@UI_StaticText@controls@dvaui@@MEBAXPEAVDrawbot@drawbot@3@@Z";
    if !exports.iter().any(|(name, _)| name == source_draw) {
        return Err(mismatch("UI_StaticText source draw export missing"));
    }
    let draws: Vec<&(Vec<u8>, u32)> = exports
        .iter()
        .filter(|(name, _)| name == DVAUI_DRAW_EXPORT)
        .collect();
    if draws.len() != 1 {
        return Err(mismatch(format!(
            "UI_StaticText::Draw export count={}",
            draws.len()
        )));
    }
    let getters: Vec<&(Vec<u8>, u32)> = exports
        .iter()
        .filter(|(name, _)| name.starts_with(DVAUI_GETTEXT_PREFIX))
        .collect();
    if getters.len() != 1 {
        return Err(mismatch(format!(
            "GetTextString export count={}",
            getters.len()
        )));
    }
    let (text, text_rva) = image.text()?;
    let rel = |rva: u32| -> Result<usize> {
        let pos = rva
            .checked_sub(text_rva)
            .ok_or_else(|| mismatch(format!("export rva {rva:#x} outside .text")))?;
        if pos as usize >= text.len() {
            return Err(mismatch(format!("export rva {rva:#x} outside .text")));
        }
        Ok(pos as usize)
    };
    let goff = rel(getters[0].1)?;
    let pro = &text[goff..text.len().min(goff + 8)];
    let disp = if pro.starts_with(&[0x48, 0x8d, 0x81]) && pro.len() >= 8 && pro[7] == 0xC3 {
        i32::from_le_bytes([pro[3], pro[4], pro[5], pro[6]])
    } else if pro.starts_with(&[0x48, 0x8d, 0x41]) && pro.len() >= 5 && pro[4] == 0xC3 {
        pro[3] as i8 as i32
    } else {
        return Err(mismatch(format!(
            "GetTextString prologue unexpected: {}",
            hex(pro)
        )));
    };
    if disp <= 0 || disp % 8 != 0 {
        return Err(mismatch(format!("text offset {disp:#x} is implausible")));
    }
    let doff = rel(draws[0].1)?;
    let dpro = &text[doff..text.len().min(doff + 0x18)];
    if !dpro.starts_with(&[0x48, 0x8b, 0xc4]) {
        return Err(mismatch("UI_StaticText::Draw prologue unexpected"));
    }
    let mut stores = vec![hex_bytes("48895810"), hex_bytes("48895818")];
    if !version.is_empty() {
        let Some(expected) = known_text_offset(&version) else {
            return Err(mismatch(format!("no known text layout for {version}")));
        };
        let Some(store) = known_text_store(&version) else {
            return Err(mismatch(format!("no known text layout for {version}")));
        };
        if disp as i64 != expected {
            return Err(mismatch(format!(
                "text offset {disp:#x} != expected {expected:#x} for {version}"
            )));
        }
        stores = vec![[0x48, 0x89, 0x58, store].to_vec()];
    }
    if !stores
        .iter()
        .any(|store| dpro.windows(store.len()).any(|window| window == store))
    {
        return Err(mismatch("UI_StaticText::Draw prologue store missing"));
    }
    let source_rva = exports
        .iter()
        .find(|(name, _)| name == source_draw)
        .map(|(_, rva)| *rva)
        .expect("source draw present");
    Ok(json!({
        "kind": "dvaui_text",
        "path": abspath(path),
        "sha256": sha,
        "known_version": version,
        "verified_build": !known_version("dvaui", &sha).is_empty(),
        "module": "dvaui.dll",
        "draw_export": String::from_utf8_lossy(DVAUI_DRAW_EXPORT).into_owned(),
        "gettext_export": String::from_utf8_lossy(&getters[0].0).into_owned(),
        "source_draw_export": String::from_utf8_lossy(source_draw).into_owned(),
        "source_draw_bytes": image.read_rva(source_rva, 12).map(hex).unwrap_or_default(),
        "source_class": ".?AVCECStaticTextElement@internal@ecp@@",
        "text_offset": disp,
        "len_offset": TEXT_LEN_OFFSET,
        "cap_offset": TEXT_CAP_OFFSET,
        "inline_capacity": TEXT_INLINE_CAPACITY,
    }))
}

pub fn checkbox_widget_profile(path: &Path) -> Result<Value> {
    let image = PeImage::open(path)?;
    let exports = image.exports()?;
    let (wrapper_name, wrapper) =
        popup_export(&exports, &[b"?UI_Draw@UI_Checkbox@controls@dvaui@@"])?;
    let (draw_name, draw) = popup_export(&exports, &[b"?Draw@UI_Checkbox@controls@dvaui@@"])?;
    let (getter_name, getter) = popup_export(
        &exports,
        &[b"?GetString@DrawCheckBoxParams@controls@dvaui@@QEBAAEBV?$basic_string@_W"],
    )?;
    let (parent_name, parent) =
        popup_export(&exports, &[b"?UI_GetParentNode@UI_Node@ui@dvaui@@QEBAPEBV"])?;
    let layout = image.read_rva(getter, 8)?;
    if !layout.starts_with(&[0x48, 0x8d, 0x81]) || layout[7] != 0xC3 {
        return Err(mismatch("checkbox text getter ABI changed"));
    }
    let offset = i32::from_le_bytes([layout[3], layout[4], layout[5], layout[6]]);
    if !(0x40..=0x400).contains(&offset) || offset % 8 != 0 {
        return Err(mismatch("checkbox draw buffer offset is not plausible"));
    }
    let functions = image.functions()?;
    let body = popup_function(&image, &functions, wrapper)?;
    let index = popup_call_index(&body, draw)?;
    let call = &body[index];
    let mut symbols = serde_json::Map::new();
    for (key, name, address, length) in [
        ("wrapper", wrapper_name, wrapper, 16usize),
        ("draw", draw_name, draw, 16),
        ("getter", getter_name, getter, 8),
        ("parent", parent_name, parent, 12),
    ] {
        symbols.insert(
            key.to_owned(),
            json!({
                "name": String::from_utf8_lossy(&name).into_owned(),
                "bytes": image.read_rva(address, length).map(hex).unwrap_or_default(),
            }),
        );
    }
    Ok(json!({
        "path": abspath(path),
        "text_offset": offset,
        "len_offset": TEXT_LEN_OFFSET,
        "cap_offset": TEXT_CAP_OFFSET,
        "inline_capacity": TEXT_INLINE_CAPACITY,
        "return_offset": call.address + call.size - wrapper,
        "symbols": symbols,
    }))
}

pub fn v2_path_export(image: &PeImage) -> Result<(Vec<u8>, u32)> {
    let exports = image.exports()?;
    let (name, rva) = popup_export(&exports, &[b"?GetStreamPath@CECStreamV2@internal@ecp@@"])?;
    let getter = image.read_rva(rva, 27)?;
    let fixed: &[u8] = &[
        0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8b, 0x01, 0x48, 0x8b, 0xda, 0xff, 0x90,
    ];
    let tail: &[u8] = &[0x48, 0x8b, 0xc3, 0x48, 0x83, 0xc4, 0x30, 0x5b, 0xc3];
    if !getter.starts_with(fixed) || getter.get(18..27) != Some(tail) {
        return Err(mismatch("effect stream path return ABI changed"));
    }
    Ok((name, rva))
}

pub fn widget_stream_path_profile(afterfxlib: &Path, dvaui: &Path) -> Result<Value> {
    let host = PeImage::open(afterfxlib)?;
    let ui = PeImage::open(dvaui)?;
    let (path_name, path_rva) = v2_path_export(&host)?;
    let ui_exports = ui.exports()?;
    let (parent_name, parent) = popup_export(
        &ui_exports,
        &[b"?UI_GetParentNode@UI_Node@ui@dvaui@@QEBAPEBV"],
    )?;
    Ok(json!({
        "path": {
            "name": String::from_utf8_lossy(&path_name).into_owned(),
            "bytes": host.read_rva(path_rva, 27).map(hex).unwrap_or_default(),
        },
        "parent": {
            "name": String::from_utf8_lossy(&parent_name).into_owned(),
            "bytes": ui.read_rva(parent, 12).map(hex).unwrap_or_default(),
        },
        "helpers": popup_path_helpers(afterfxlib, None)?,
    }))
}

pub fn popup_menu_profile(path: &Path) -> Result<Value> {
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    let dvaui = PeImage::open(path)?;
    let afterfxlib = PeImage::open(folder.join("AfterFXLib.dll"))?;
    let tdb = PeImage::open(folder.join("TDB.dll"))?;
    let dvaui_exports = dvaui.exports()?;
    let host_exports = afterfxlib.exports()?;
    let tdb_exports = tdb.exports()?;
    let specs: [(&str, &[u8], &[u8]); 13] = [
        ("osbuilder", b"?DoPopupMenu@UI_Popup@controls@dvaui@@MEAAX", b"dvaui"),
        ("custom", b"?DoCustomDrawnFlyoutMenu@UI_Popup@", b"dvaui"),
        ("flyoutitem", b"?CreateFlyoutMenuItem@UI_Popup@", b"dvaui"),
        ("flyoutctor", b"??0BasicMenuItem@controls@dvaui@@QEAA@HAEBV?$basic_string@E", b"dvaui"),
        ("osappend", b"?AppendItem@OS_Menu@utility@dvaui@@UEAAHAEBV?$basic_string@_WU?$char_traits@_W@std@@U?$STLAllocator@_W@allocator@dvacore@@@std@@V?$IntrusivePtr", b"dvaui"),
        ("items", b"?GetItems@UI_Popup@", b"dvaui"),
        ("parent", b"?UI_GetParentNode@UI_Node@ui@dvaui@@QEBAPEBV", b"dvaui"),
        ("path", b"?GetStreamPath@CECStreamV2@internal@ecp@@", b"afterfxlib"),
        ("dtor", b"??1TDB_StreamIDPath@@", b"tdb"),
        ("length", b"?GetLength@TDB_StreamIDPath@@", b"tdb"),
        ("component", b"?GetComponent@TDB_StreamIDPath@@", b"tdb"),
        ("match", b"?GetMatchName@TDB_StreamID@@", b"tdb"),
        ("name", b"?GetName@TDB_MatchName@@", b"tdb"),
    ];
    let mut all: Vec<(&str, Vec<u8>, &[u8], u32)> = Vec::new();
    for (key, prefix, kind) in specs {
        let exports = match kind {
            b"dvaui" => &dvaui_exports,
            b"afterfxlib" => &host_exports,
            _ => &tdb_exports,
        };
        let (name, rva) = popup_export(exports, &[prefix])?;
        all.push((key, name, kind, rva));
    }
    if dvaui_exports
        .iter()
        .any(|(name, _)| name.starts_with(b"?BuildUIMenuFromItems@UI_Popup@"))
    {
        for (key, prefix) in [
            ("builder", b"?BuildUIMenuFromItems@UI_Popup@".as_slice()),
            (
                "append",
                b"?AppendItem@UI_Menu@controls@dvaui@@QEAA?AV?$IntrusivePtr@VUI_MenuItem@"
                    .as_slice(),
            ),
        ] {
            let (name, rva) = popup_export(&dvaui_exports, &[prefix])?;
            all.push((key, name, b"dvaui", rva));
        }
    }
    let mut symbols = serde_json::Map::new();
    for (key, name, kind, rva) in &all {
        let image = match *kind {
            b"dvaui" => &dvaui,
            b"afterfxlib" => &afterfxlib,
            _ => &tdb,
        };
        symbols.insert(
            (*key).to_owned(),
            json!({
                "module": String::from_utf8_lossy(kind).into_owned(),
                "name": String::from_utf8_lossy(name).into_owned(),
                "bytes": image.read_rva(*rva, 12).map(hex).unwrap_or_default(),
            }),
        );
    }
    v2_path_export(&afterfxlib)?;
    let length = all
        .iter()
        .find(|(key, _, _, _)| *key == "length")
        .expect("length")
        .3;
    if tdb.read_rva(length, 12).map(hex).unwrap_or_default() != "488bc1488b4910482b480848" {
        return Err(mismatch("effect popup path bounds layout changed"));
    }
    let address = |key: &str| -> u32 {
        all.iter()
            .find(|(name, _, _, _)| *name == key)
            .map(|(_, _, _, rva)| *rva)
            .expect("menu symbol")
    };
    let functions = dvaui.functions()?;
    let mut profile = serde_json::Map::new();
    profile.insert("symbols".to_owned(), Value::Object(symbols.clone()));
    if let Some((_, _, _, builder)) = all.iter().find(|(key, _, _, _)| *key == "builder") {
        let body = popup_function(&dvaui, &functions, *builder)?;
        let call = popup_call_index(&body, address("append"))?;
        profile.insert(
            "builder_bytes".to_owned(),
            symbols["builder"]["bytes"].clone(),
        );
        profile.insert(
            "label_return_offset".to_owned(),
            json!(body[call].address + body[call].size - *builder),
        );
    }
    let osbuilder = address("osbuilder");
    let body = popup_function(&dvaui, &functions, osbuilder)?;
    let calls: Vec<&Decoded> = body
        .iter()
        .enumerate()
        .filter(|(index, instruction)| {
            *index >= 2
                && instruction.bytes == [0xFF, 0x50, 0x38]
                && body[index - 2].mnemonic == "mov"
                && body[index - 1].mnemonic == "mov"
                && body[index - 2].op_str_all().starts_with("rdx, ")
                && body[index - 1].op_str_all().starts_with("rcx, ")
        })
        .map(|(_, instruction)| instruction)
        .collect();
    if calls.len() != 1 {
        return Err(mismatch(
            "OS popup menu label callsite unavailable or ambiguous",
        ));
    }
    let custom = address("custom");
    let body = popup_function(&dvaui, &functions, custom)?;
    let index = popup_call_index(&body, address("flyoutitem"))?;
    let item = &body[index];
    let step = dvaui.read_rva(item.address + item.size, 8)?;
    let stride = u32::from_le_bytes([step[4], step[5], step[6], step[7]]);
    if !step.starts_with(&[0x90, 0x48, 0x81, 0xc3])
        || !(32..=2048).contains(&stride)
        || stride % 8 != 0
    {
        return Err(mismatch("popup descriptor stride changed"));
    }
    let flyoutitem = address("flyoutitem");
    let body = popup_function(&dvaui, &functions, flyoutitem)?;
    let label = &body[popup_call_index(&body, address("flyoutctor"))?];
    profile.insert("descriptor_stride".to_owned(), json!(stride));
    profile.insert(
        "flyout_item_return_offset".to_owned(),
        json!(item.address + item.size - custom),
    );
    profile.insert(
        "flyout_ctor_return_offset".to_owned(),
        json!(label.address + label.size - flyoutitem),
    );
    profile.insert(
        "os_builder_bytes".to_owned(),
        symbols["osbuilder"]["bytes"].clone(),
    );
    profile.insert(
        "os_label_return_offset".to_owned(),
        json!(calls[0].address + calls[0].size - osbuilder),
    );
    Ok(Value::Object(profile))
}
