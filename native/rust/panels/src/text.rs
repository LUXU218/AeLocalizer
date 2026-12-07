use crate::{Result, fail};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use std::borrow::Cow;

pub(crate) struct Text {
    pub value: String,
    format: Format,
    bom: Vec<u8>,
}

enum Format {
    Utf8,
    Utf16(bool),
    Legacy(&'static Encoding),
}

impl Text {
    pub fn decode(raw: &[u8]) -> Result<Self> {
        if let Some((charset, size)) = Encoding::for_bom(raw) {
            let value = charset
                .decode_without_bom_handling_and_without_replacement(&raw[size..])
                .ok_or_else(|| crate::Error::Invalid("文件编码无法严格识别".into()))?;
            let format = if charset == UTF_8 {
                Format::Utf8
            } else {
                Format::Utf16(charset == UTF_16LE)
            };
            return Ok(Self {
                value: value.into_owned(),
                format,
                bom: raw[..size].to_vec(),
            });
        }
        if let Ok(value) = std::str::from_utf8(raw) {
            return Ok(Self {
                value: value.to_owned(),
                format: Format::Utf8,
                bom: Vec::new(),
            });
        }
        if let Some(charset) =
            local_charset().filter(|encoding| ![UTF_8, UTF_16LE, UTF_16BE].contains(encoding))
            && let Some(value) = charset.decode_without_bom_handling_and_without_replacement(raw)
        {
            let (bytes, _, lossy) = charset.encode(&value);
            if !lossy && bytes == raw {
                return Ok(Self {
                    value: value.into_owned(),
                    format: Format::Legacy(charset),
                    bom: Vec::new(),
                });
            }
        }
        fail("文件编码无法严格识别")
    }

    pub fn encode(&self, value: &str) -> Result<Vec<u8>> {
        let content = match self.format {
            Format::Utf8 => Cow::Borrowed(value.as_bytes()),
            Format::Utf16(little_endian) => Cow::Owned(
                value
                    .encode_utf16()
                    .flat_map(|unit| {
                        if little_endian {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        }
                    })
                    .collect(),
            ),
            Format::Legacy(charset) => {
                let (bytes, _, lossy) = charset.encode(value);
                if lossy {
                    return fail("译文无法用文件原有编码表示");
                }
                bytes
            }
        };
        let mut bytes = self.bom.clone();
        bytes.extend_from_slice(&content);
        Ok(bytes)
    }
}

fn local_charset() -> Option<&'static Encoding> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetACP() -> u32;
        }
        let page = unsafe { GetACP() };
        let label = match page {
            874 => "windows-874".into(),
            932 => "shift_jis".into(),
            936 => "gbk".into(),
            949 => "euc-kr".into(),
            950 => "big5".into(),
            1250..=1258 => format!("windows-{page}"),
            54936 => "gb18030".into(),
            _ => return None,
        };
        Encoding::for_label(label.as_bytes())
    }
    #[cfg(not(windows))]
    None
}
