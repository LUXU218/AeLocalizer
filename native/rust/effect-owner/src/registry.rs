//! Read-only AE effect registry (display name, match name, category).

use std::collections::{BTreeMap, BTreeSet};

use aelocalizer_popup_scan::{Profile, ReadOnlyMemory};
use encoding_rs::{GBK, WINDOWS_1252};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectRecord {
    pub address: u64,
    pub display_name: String,
    pub match_name: String,
    pub category: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub display_name: String,
    pub match_name: String,
    pub category: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryLayout {
    pub offset: u64,
    pub encoding: String,
    pub match_encoding: String,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("{0}")]
    Message(String),
}

type Result<T> = std::result::Result<T, RegistryError>;

const DISPLAY_RANGE: std::ops::Range<usize> = 16..64;
const MATCH_RANGE: std::ops::Range<usize> = 64..96;
const CATEGORY_RANGE: std::ops::Range<usize> = 96..160;
const MAX_REGISTRY_ITEMS: usize = 32_768;
const MAX_VECTOR_OFFSET: u64 = 128;
const VECTOR_ITEM_SIZE: usize = 16;
type RawRecord = [u8; 160];
type RawFields<'a> = (&'a [u8], &'a [u8], &'a [u8]);
type NamePair<'a> = (&'a str, &'a str);

/// Prove an unadopted registry layout against AE's own scripting catalog.
/// The profile's encoding is a tie-breaker only when both same-encoding reads
/// match the same vector. Separate matching vectors remain ambiguous.
pub fn fit_registry(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    flt_base: u64,
    host_catalog: &[CatalogEntry],
) -> Result<RegistryLayout> {
    let mut named = BTreeMap::new();
    let mut unnamed = Vec::new();
    for entry in host_catalog {
        let names = (entry.display_name.as_str(), entry.category.as_str());
        if entry.match_name.is_empty() {
            unnamed.push(names);
        } else if named
            .insert(entry.match_name.as_str(), names)
            .is_some_and(|previous| previous != names)
        {
            return Err(RegistryError::Message(format!(
                "AE 效果目录内部标识对应不同的名称或分类: {}",
                entry.match_name
            )));
        }
    }
    let total = named.len() + unnamed.len();
    if named.len() < 2 || named.len() >= MAX_REGISTRY_ITEMS || total > MAX_REGISTRY_ITEMS {
        return Err(RegistryError::Message(format!(
            "AE 效果目录数量异常: {} 个内部标识, {} 个无名条目",
            named.len(),
            unnamed.len()
        )));
    }
    if flt_base == 0 || profile.manager == 0 || profile.fc_vtable == 0 {
        return Err(RegistryError::Message("效果目录 profile 字段不完整".into()));
    }
    let add = |base: u64, offset: u64| {
        base.checked_add(offset)
            .ok_or_else(|| RegistryError::Message("效果目录地址溢出".into()))
    };
    let manager = read_u64(memory, add(flt_base, profile.manager)?)?;
    if manager == 0 {
        return Err(RegistryError::Message("效果目录管理对象尚未建立".into()));
    }
    let fc_vtable = add(flt_base, profile.fc_vtable)?;
    let mut same = Vec::new();
    let mut cross = Vec::new();
    for offset in (0..=MAX_VECTOR_OFFSET).step_by(8) {
        let Ok(rows) = read_candidate(memory, add(manager, offset)?, total, fc_vtable) else {
            continue;
        };
        let utf8 = catalog_matches(&rows, &named, &unnamed, "utf8", "utf8");
        let mbcs = catalog_matches(&rows, &named, &unnamed, "mbcs", "mbcs");
        if utf8 || mbcs {
            same.push((offset, utf8, mbcs));
        } else if same.is_empty() && catalog_matches(&rows, &named, &unnamed, "utf8", "mbcs") {
            // On some older builds display names are UTF-8 and match names
            // use the Windows code page. Use this only if same encoding failed.
            cross.push(offset);
        }
    }

    match same.as_slice() {
        [(offset, utf8, mbcs)] => {
            let encoding = match (*utf8, *mbcs, profile.encoding.as_str()) {
                (true, false, _) | (true, true, "utf8" | "utf-8") => "utf8",
                (false, true, _) | (true, true, "mbcs" | "gbk") => "mbcs",
                _ => return Err(RegistryError::Message("完整效果目录匹配多种编码".into())),
            };
            return Ok(layout(*offset, encoding, ""));
        }
        [] => {}
        _ => return Err(ambiguous_vectors(same.len())),
    }

    match cross.as_slice() {
        [offset] => Ok(layout(*offset, "utf8", "mbcs")),
        [] => Err(RegistryError::Message(format!(
            "完整效果目录向量未找到与 AE 自报的 {total} 个条目一致的证据"
        ))),
        _ => Err(ambiguous_vectors(cross.len())),
    }
}

fn layout(offset: u64, encoding: &str, match_encoding: &str) -> RegistryLayout {
    RegistryLayout {
        offset,
        encoding: encoding.into(),
        match_encoding: match_encoding.into(),
    }
}

fn ambiguous_vectors(count: usize) -> RegistryError {
    RegistryError::Message(format!("完整效果目录匹配 {count} 个向量"))
}

fn read_candidate(
    memory: &dyn ReadOnlyMemory,
    vector: u64,
    count: usize,
    fc_vtable: u64,
) -> Result<Vec<RawRecord>> {
    let (begin, end) = read_vector(memory, vector)?;
    let length = count * VECTOR_ITEM_SIZE;
    if end.checked_sub(begin) != Some(length as u64) {
        return Err(RegistryError::Message("AE 效果目录数量不符".into()));
    }
    let entries = read(memory, begin, length)?;
    let mut rows = Vec::with_capacity(count);
    let mut seen = BTreeSet::<[u8; 32]>::new();
    for chunk in entries.as_chunks::<VECTOR_ITEM_SIZE>().0 {
        let raw = read_record(memory, word(chunk), fc_vtable)?;
        let (_, key, _) = fields(&raw)?;
        if !key.is_empty() && !seen.insert(raw[MATCH_RANGE].try_into().expect("32 bytes")) {
            return Err(RegistryError::Message("AE 效果目录内存内部标识重复".into()));
        }
        rows.push(raw);
    }
    Ok(rows)
}

fn catalog_matches(
    rows: &[RawRecord],
    named: &BTreeMap<&str, NamePair<'_>>,
    unnamed: &[NamePair<'_>],
    encoding: &str,
    match_encoding: &str,
) -> bool {
    let mut seen = BTreeSet::new();
    let mut remaining = unnamed.to_vec();
    for row in rows {
        let Ok((display, key, category)) = fields(row) else {
            return false;
        };
        let displays = field_readings(display, encoding);
        let categories = field_readings(category, encoding);
        let matches = |(display, category): NamePair<'_>| {
            displays.iter().any(|value| value == display)
                && categories.iter().any(|value| value == category)
        };
        if let Some(key) = decode_catalog_field(key, match_encoding) {
            let Some((&key, &names)) = named.get_key_value(key.as_str()) else {
                return false;
            };
            if !seen.insert(key) || !matches(names) {
                return false;
            }
        } else {
            let Some(index) = remaining.iter().copied().position(matches) else {
                return false;
            };
            remaining.remove(index);
        }
    }
    seen.len() == named.len() && remaining.is_empty()
}

fn field_readings(raw: &[u8], encoding: &str) -> Vec<String> {
    if raw.is_empty() {
        return vec![String::new()];
    }
    if let Some(value) = decode_catalog_field(raw, encoding) {
        return vec![value];
    }
    let latin1: String = raw.iter().map(|&byte| char::from(byte)).collect();
    if raw
        .iter()
        .any(|byte| matches!(byte, 0x81 | 0x8d | 0x8f | 0x90 | 0x9d))
    {
        // These bytes cannot be decoded using the strict CP1252 codec.
        return vec![latin1];
    }
    let (cp1252, _) = WINDOWS_1252.decode_without_bom_handling(raw);
    vec![latin1, cp1252.into_owned()]
}

fn decode_catalog_field(raw: &[u8], encoding: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if encoding == "utf8" {
        return std::str::from_utf8(raw).ok().map(str::to_owned);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            input: *const u8,
            input_len: i32,
            output: *mut u16,
            output_len: i32,
        ) -> i32;
    }
    const CP_ACP: u32 = 0;
    const MB_ERR_INVALID_CHARS: u32 = 8;
    let mut wide = [0_u16; CATEGORY_RANGE.end - CATEGORY_RANGE.start];
    // All fields fit in 64 input bytes, and the Win32 call writes at most
    // the supplied output length. Strict ACP decoding mirrors Python mbcs.
    let written = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MB_ERR_INVALID_CHARS,
            raw.as_ptr(),
            raw.len() as i32,
            wide.as_mut_ptr(),
            wide.len() as i32,
        )
    };
    (written > 0)
        .then(|| String::from_utf16(&wide[..written as usize]).ok())
        .flatten()
}

pub fn read_effects(
    memory: &dyn ReadOnlyMemory,
    profile: &Profile,
    flt_base: u64,
) -> Result<Vec<EffectRecord>> {
    if profile.manager == 0
        || profile.registry_vector == 0
        || profile.fc_vtable == 0
        || profile.name_get == 0
        || profile.match_get == 0
        || profile.category_get == 0
    {
        return Err(RegistryError::Message("效果目录 profile 字段不完整".into()));
    }
    for (rva, expected) in [
        (profile.name_get, [0x48, 0x8d, 0x41, 0x10, 0xc3]),
        (profile.match_get, [0x48, 0x8d, 0x41, 0x40, 0xc3]),
        (profile.category_get, [0x48, 0x8d, 0x41, 0x60, 0xc3]),
    ] {
        let actual = read(memory, flt_base.saturating_add(rva), expected.len())?;
        if actual != expected {
            return Err(RegistryError::Message(
                "AE 名称字段接口校验失败,未执行读取".into(),
            ));
        }
    }
    let manager = read_u64(memory, flt_base.saturating_add(profile.manager))?;
    let (begin, end) = read_vector(memory, manager.saturating_add(profile.registry_vector))?;
    if begin == 0
        || end < begin
        || (end - begin) % 16 != 0
        || !(1..=32_768).contains(&((end - begin) / 16))
    {
        return Err(RegistryError::Message(
            "AE 效果目录结构不符,未执行读取".into(),
        ));
    }
    let data = read(memory, begin, (end - begin) as usize)?;
    let fc_vtable = flt_base.saturating_add(profile.fc_vtable);
    let match_encoding = if profile.match_encoding.is_empty() {
        profile.encoding.as_str()
    } else {
        profile.match_encoding.as_str()
    };
    let mut out = Vec::new();
    for chunk in data.as_chunks::<VECTOR_ITEM_SIZE>().0 {
        let address = word(chunk);
        if address == 0 {
            continue;
        }
        let raw = read_record(memory, address, fc_vtable)?;
        let (display_raw, match_raw, category_raw) = fields(&raw)?;
        let Some(match_name) = decode_strict(match_raw, match_encoding) else {
            continue;
        };
        if match_name.is_empty() {
            continue;
        }
        let display_name = decode_display(display_raw, &profile.encoding);
        let category = decode_display(category_raw, &profile.encoding);
        out.push(EffectRecord {
            address,
            display_name,
            match_name,
            category,
        });
    }
    Ok(out)
}

fn read_record(memory: &dyn ReadOnlyMemory, address: u64, fc_vtable: u64) -> Result<RawRecord> {
    let raw = read(memory, address, 160)?;
    if word(&raw) != fc_vtable {
        return Err(RegistryError::Message(
            "AE 效果目录对象类型不符,未执行读取".into(),
        ));
    }
    Ok(raw.try_into().expect("160 bytes"))
}

fn fields(raw: &RawRecord) -> Result<RawFields<'_>> {
    Ok((
        field(&raw[DISPLAY_RANGE])?,
        field(&raw[MATCH_RANGE])?,
        field(&raw[CATEGORY_RANGE])?,
    ))
}

fn field(raw: &[u8]) -> Result<&[u8]> {
    let Some(nul) = raw.iter().position(|byte| *byte == 0) else {
        return Err(RegistryError::Message(
            "AE 效果名称字段未终止,未执行读取".into(),
        ));
    };
    Ok(&raw[..nul])
}

fn read(memory: &dyn ReadOnlyMemory, address: u64, size: usize) -> Result<Vec<u8>> {
    if address == 0 {
        return Err(RegistryError::Message("效果目录读到空地址".into()));
    }
    let bytes = memory
        .read(address, size)
        .map_err(|error| RegistryError::Message(format!("效果目录读取失败: {error}")))?;
    if bytes.len() != size {
        return Err(RegistryError::Message("效果目录读取长度不符".into()));
    }
    Ok(bytes)
}

fn read_u64(memory: &dyn ReadOnlyMemory, address: u64) -> Result<u64> {
    Ok(word(&read(memory, address, 8)?))
}

fn read_vector(memory: &dyn ReadOnlyMemory, address: u64) -> Result<(u64, u64)> {
    let vector = read(memory, address, 16)?;
    Ok((word(&vector), word(&vector[8..])))
}

fn word(raw: &[u8]) -> u64 {
    u64::from_le_bytes(raw[..8].try_into().expect("8 bytes"))
}

fn decode_strict(raw: &[u8], encoding: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    match encoding.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => std::str::from_utf8(raw).ok().map(str::to_owned),
        "mbcs" | "gbk" | "gb18030" => {
            let (text, _, had_errors) = GBK.decode(raw);
            (!had_errors).then(|| text.into_owned())
        }
        _ => std::str::from_utf8(raw).ok().map(str::to_owned),
    }
}

fn decode_display(raw: &[u8], encoding: &str) -> String {
    decode_strict(raw, encoding).unwrap_or_else(|| raw.iter().map(|byte| *byte as char).collect())
}
