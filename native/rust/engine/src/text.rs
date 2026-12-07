use encoding_rs::{BIG5, EUC_KR, GBK, SHIFT_JIS, WINDOWS_1252};

use crate::win::ansi_code_page;

fn cut(raw: &[u8]) -> &[u8] {
    match raw.iter().position(|byte| *byte == 0) {
        Some(index) => &raw[..index],
        None => raw,
    }
}

fn latin1(raw: &[u8]) -> String {
    raw.iter().map(|byte| char::from(*byte)).collect()
}

fn codec() -> &'static encoding_rs::Encoding {
    match ansi_code_page() {
        936 => GBK,
        950 => BIG5,
        932 => SHIFT_JIS,
        949 => EUC_KR,
        _ => WINDOWS_1252,
    }
}

/// Decode a NUL-terminated registry name. Bytes that cannot be decoded with
/// the build's encoding fall back to one character per byte, matching AE.
pub fn decode_name(raw: &[u8], encoding: &str) -> String {
    let raw = cut(raw);
    if raw.is_empty() {
        return String::new();
    }
    if encoding == "utf8" {
        return std::str::from_utf8(raw)
            .map(str::to_owned)
            .unwrap_or_else(|_| latin1(raw));
    }
    match codec().decode_without_bom_handling_and_without_replacement(raw) {
        Some(text) => text.into_owned(),
        None => latin1(raw),
    }
}

/// `true` when the internal name cannot be read with this build's encoding;
/// such effects can never be located or renamed.
pub fn nameless(raw: &[u8], encoding: &str) -> bool {
    let raw = cut(raw);
    if raw.is_empty() {
        return true;
    }
    if encoding == "utf8" {
        std::str::from_utf8(raw).is_err()
    } else {
        codec()
            .decode_without_bom_handling_and_without_replacement(raw)
            .is_none()
    }
}

pub fn decode_utf16le(raw: &[u8]) -> String {
    let mut units = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.as_chunks::<2>().0 {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_names_cut_at_nul_and_fall_back_per_byte() {
        assert_eq!(decode_name(b"Glow\0tail", "utf8"), "Glow");
        assert_eq!(decode_name(&[0xff, b'A', 0], "utf8"), "\u{ff}A");
        assert!(nameless(&[0xff, 0], "utf8"));
        assert!(!nameless(b"Glow\0", "utf8"));
    }

    #[test]
    fn utf16_names_stop_at_the_terminator() {
        let raw: Vec<u8> = "模糊\0后"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_utf16le(&raw), "模糊");
    }
}
