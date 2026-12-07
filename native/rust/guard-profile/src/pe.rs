use std::{
    fs, io,
    path::{Path, PathBuf},
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(
        "unverified AE build ({module} sha256={prefix}); refusing to hook",
        prefix = .sha256.get(..16).unwrap_or(.sha256)
    )]
    Unverified { module: String, sha256: String },
    #[error("{0}")]
    Mismatch(String),
}

pub type Result<T> = std::result::Result<T, ProfileError>;

pub fn mismatch(message: impl Into<String>) -> ProfileError {
    ProfileError::Mismatch(message.into())
}

#[derive(Clone, Debug)]
pub struct Section {
    pub name: Vec<u8>,
    pub vaddr: u32,
    pub vsize: u32,
    pub rawptr: u32,
    pub rawsz: u32,
    pub(crate) characteristics: u32,
}

#[derive(Clone, Debug)]
pub struct PeImage {
    pub path: PathBuf,
    pub raw: Vec<u8>,
    pub(crate) machine: u16,
    pub image_base: u64,
    pub size_of_image: u32,
    pub export_dir: (u32, u32),
    pub import_dir: (u32, u32),
    pub exception_dir: (u32, u32),
    pub sections: Vec<Section>,
}

impl PeImage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let raw = fs::read(&path).map_err(|source| ProfileError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(path, raw)
    }

    pub fn parse(path: PathBuf, raw: Vec<u8>) -> Result<Self> {
        if raw.len() < 0x40 || &raw[..2] != b"MZ" {
            return Err(mismatch(format!("not a PE image: {}", path.display())));
        }
        let e = u32_at(&raw, 0x3C)? as usize;
        if raw.get(e..e + 4) != Some(b"PE\0\0") {
            return Err(mismatch(format!("bad PE header: {}", path.display())));
        }
        let coff = e + 4;
        let machine = u16_at(&raw, coff)?;
        let nsect = u16_at(&raw, coff + 2)?;
        let optsz = u16_at(&raw, coff + 16)?;
        if optsz < 0x70 {
            return Err(mismatch(format!("bad optional header: {}", path.display())));
        }
        let opt = coff + 20;
        if u16_at(&raw, opt)? != 0x20B {
            return Err(mismatch(format!("not PE32+ (x64): {}", path.display())));
        }
        let image_base = u64_at(&raw, opt + 24)?;
        let size_of_image = u32_at(&raw, opt + 56)?;
        let ndirs = u32_at(&raw, opt + 108)?;
        let export_dir = if ndirs >= 1 {
            (u32_at(&raw, opt + 112)?, u32_at(&raw, opt + 116)?)
        } else {
            (0, 0)
        };
        let exception_dir = if ndirs >= 4 && optsz >= 144 {
            (u32_at(&raw, opt + 136)?, u32_at(&raw, opt + 140)?)
        } else {
            (0, 0)
        };
        let import_dir = if ndirs >= 2 {
            (u32_at(&raw, opt + 120)?, u32_at(&raw, opt + 124)?)
        } else {
            (0, 0)
        };
        let mut sections = Vec::with_capacity(nsect as usize);
        for i in 0..nsect as usize {
            let s = opt + optsz as usize + i * 40;
            let name = raw
                .get(s..s + 8)
                .ok_or_else(|| mismatch("truncated PE section"))?
                .iter()
                .copied()
                .take_while(|byte| *byte != 0)
                .collect();
            let vsize = u32_at(&raw, s + 8)?;
            let vaddr = u32_at(&raw, s + 12)?;
            let rawsz = u32_at(&raw, s + 16)?;
            let rawptr = u32_at(&raw, s + 20)?;
            let characteristics = u32_at(&raw, s + 36)?;
            sections.push(Section {
                name,
                vaddr,
                vsize: vsize.max(rawsz),
                rawptr,
                rawsz,
                characteristics,
            });
        }
        Ok(Self {
            path,
            raw,
            machine,
            image_base,
            size_of_image,
            export_dir,
            import_dir,
            exception_dir,
            sections,
        })
    }

    pub(crate) fn section(&self, rva: u32) -> Option<&Section> {
        self.sections
            .iter()
            .find(|section| section.vaddr <= rva && rva < section.vaddr.wrapping_add(section.vsize))
    }

    pub fn raw_offset(&self, rva: u32) -> Result<usize> {
        let section = self
            .section(rva)
            .ok_or_else(|| mismatch(format!("rva {rva:#x} outside sections")))?;
        let off = section.rawptr as i64 + rva as i64 - section.vaddr as i64;
        if off < 0 || off as usize >= self.raw.len() {
            return Err(mismatch(format!("rva {rva:#x} outside file")));
        }
        Ok(off as usize)
    }

    pub fn rva_of_raw(&self, off: usize) -> Result<u32> {
        for section in &self.sections {
            let start = section.rawptr as usize;
            if start <= off && off < start + section.rawsz as usize {
                return Ok(section.vaddr.wrapping_add((off - start) as u32));
            }
        }
        Err(mismatch(format!("file offset {off:#x} outside sections")))
    }

    pub fn read_rva(&self, rva: u32, n: usize) -> Result<&[u8]> {
        let off = self.raw_offset(rva)?;
        self.raw
            .get(off..off + n)
            .ok_or_else(|| mismatch(format!("rva {rva:#x} truncated")))
    }

    pub fn u16_rva(&self, rva: u32) -> Result<u16> {
        let bytes = self.read_rva(rva, 2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub fn u32_rva(&self, rva: u32) -> Result<u32> {
        let bytes = self.read_rva(rva, 4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn u64_rva(&self, rva: u32) -> Result<u64> {
        let bytes = self.read_rva(rva, 8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
    }

    pub fn cstring_rva(&self, rva: u32, maxlen: usize) -> Option<Vec<u8>> {
        let off = self.raw_offset(rva).ok()?;
        let end = self.raw[off..self.raw.len().min(off + maxlen)]
            .iter()
            .position(|byte| *byte == 0)
            .map(|pos| off + pos)?;
        Some(self.raw[off..end].to_vec())
    }

    pub fn in_image(&self, va: u64) -> bool {
        self.image_base <= va && va < self.image_base.wrapping_add(self.size_of_image as u64)
    }

    pub fn exports(&self) -> Result<Vec<(Vec<u8>, u32)>> {
        let (rva, size) = self.export_dir;
        if rva == 0 || size == 0 {
            return Ok(Vec::new());
        }
        let end = rva
            .checked_add(size)
            .filter(|end| *end <= self.size_of_image)
            .ok_or_else(|| mismatch("export directory outside image"))?;
        if end - rva < 40 {
            return Err(mismatch("truncated export directory"));
        }
        let nfuncs = self.u32_rva(rva + 20)?;
        let nnames = self.u32_rva(rva + 24)?;
        let funcs = self.u32_rva(rva + 28)?;
        let names = self.u32_rva(rva + 32)?;
        let ords = self.u32_rva(rva + 36)?;
        if nnames > 65536 || nfuncs > 65536 {
            return Err(mismatch("unreasonable export table"));
        }
        let mut out = Vec::with_capacity(nnames as usize);
        for i in 0..nnames {
            let name_rva = self.u32_rva(array_entry(names, 4 * i)?)?;
            let Some(name) = self.cstring_rva(name_rva, 2048) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let o = u32::from(self.u16_rva(array_entry(ords, 2 * i)?)?);
            if o >= nfuncs {
                continue;
            }
            let func = self.u32_rva(array_entry(funcs, 4 * o)?)?;
            out.push((name, func));
        }
        Ok(out)
    }

    pub fn text(&self) -> Result<(&[u8], u32)> {
        let section = self
            .sections
            .iter()
            .find(|section| section.name == b".text" && section.rawsz != 0)
            .ok_or_else(|| mismatch("no .text section"))?;
        let start = section.rawptr as usize;
        let end = start + section.rawsz as usize;
        let text = self
            .raw
            .get(start..end)
            .ok_or_else(|| mismatch("truncated .text section"))?;
        Ok((text, section.vaddr))
    }

    pub fn rdata_blocks(&self) -> Vec<(&[u8], u32, usize)> {
        self.sections
            .iter()
            .filter(|section| {
                (section.name == b".rdata" || section.name == b".data") && section.rawsz != 0
            })
            .filter_map(|section| {
                let start = section.rawptr as usize;
                let end = start + section.rawsz as usize;
                self.raw
                    .get(start..end)
                    .map(|data| (data, section.vaddr, start))
            })
            .collect()
    }

    pub fn functions(&self) -> Result<Vec<RuntimeFunction>> {
        let (directory, size) = self.exception_dir;
        if directory == 0 || !(12..=4 * 1024 * 1024).contains(&size) || size % 12 != 0 {
            return Err(mismatch("no valid function table"));
        }
        let bytes = self.read_rva(directory, size as usize)?;
        Ok(bytes
            .as_chunks::<12>()
            .0
            .iter()
            .map(|chunk| RuntimeFunction {
                start: u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                end: u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                unwind: u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
            })
            .collect())
    }

    /// Imported symbol slots as `(dll_lowercase, name, iat_rva)`.
    pub fn imports(&self) -> Result<Vec<(String, String, u32)>> {
        let (directory, size) = self.import_dir;
        if directory == 0 || size == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for index in 0..1024 {
            let descriptor_rva = array_entry(directory, index * 20)?;
            let descriptor = self.read_rva(descriptor_rva, 20)?;
            let original = u32::from_le_bytes(descriptor[0..4].try_into().unwrap());
            let name_rva = u32::from_le_bytes(descriptor[12..16].try_into().unwrap());
            let first_thunk = u32::from_le_bytes(descriptor[16..20].try_into().unwrap());
            if original == 0 && name_rva == 0 && first_thunk == 0 {
                break;
            }
            let Some(dll) = self.cstring_rva(name_rva, 260) else {
                continue;
            };
            let dll = String::from_utf8_lossy(&dll).to_ascii_lowercase();
            let lookup = if original != 0 { original } else { first_thunk };
            for slot in 0..65536u32 {
                let Some(value) = lookup
                    .checked_add(slot * 8)
                    .and_then(|rva| self.u64_rva(rva).ok())
                else {
                    break;
                };
                if value == 0 {
                    break;
                }
                let iat_rva = array_entry(first_thunk, slot * 8)?;
                if value >> 63 != 0 {
                    out.push((dll.clone(), format!("#{}", value & 0xffff), iat_rva));
                    continue;
                }
                let Some(name) = u32::try_from(value)
                    .ok()
                    .and_then(|rva| rva.checked_add(2))
                    .and_then(|rva| self.cstring_rva(rva, 512))
                else {
                    continue;
                };
                out.push((
                    dll.clone(),
                    String::from_utf8_lossy(&name).into_owned(),
                    iat_rva,
                ));
            }
        }
        Ok(out)
    }
}

fn array_entry(base: u32, offset: u32) -> Result<u32> {
    base.checked_add(offset)
        .ok_or_else(|| mismatch("PE table entry outside address range"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeFunction {
    pub start: u32,
    pub end: u32,
    pub unwind: u32,
}

fn u16_at(raw: &[u8], off: usize) -> Result<u16> {
    let bytes = raw
        .get(off..off + 2)
        .ok_or_else(|| mismatch("truncated PE"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(raw: &[u8], off: usize) -> Result<u32> {
    let bytes = raw
        .get(off..off + 4)
        .ok_or_else(|| mismatch("truncated PE"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn u64_at(raw: &[u8], off: usize) -> Result<u64> {
    let bytes = raw
        .get(off..off + 8)
        .ok_or_else(|| mismatch("truncated PE"))?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
}

pub fn sha256_file(path: impl AsRef<Path>) -> Result<String> {
    use sha2::{Digest, Sha256};
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|source| ProfileError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}
