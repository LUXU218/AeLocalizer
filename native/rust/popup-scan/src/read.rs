//! Read-only memory surface and bounded readers shared by discovery and records.

use std::io;

use crate::{
    Result, ScanError,
    host::{MAX_USER_ADDRESS, Process, Region},
};

pub(crate) const MEM_COMMIT: u32 = 0x1000;
pub(crate) const MEM_PRIVATE: u32 = 0x20000;
pub(crate) const PAGE_READWRITE: u32 = 0x04;
pub(crate) const PAGE_GUARD: u32 = 0x100;
pub(crate) const MAX_STREAMS: usize = 8192;
pub(crate) const BLOCK: usize = 4 * 1024 * 1024;
const PARADE_HEADER_WORDS: usize = 5;
pub(crate) const PARADE_SCAN_OVERLAP: usize = PARADE_HEADER_WORDS * 8 - 1;

/// Minimal read-only surface required by the discovery layer.
///
/// Implementations must not expose write operations. Production uses
/// [`Process`] (opened with `PROCESS_VM_READ`); tests use an isolated map.
pub trait ReadOnlyMemory {
    fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>>;
    fn read_into(&self, address: u64, buffer: &mut [u8]) -> io::Result<()> {
        let bytes = self.read(address, buffer.len())?;
        if bytes.len() != buffer.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer.copy_from_slice(&bytes);
        Ok(())
    }
    fn region_at(&self, address: u64) -> Option<Region>;
    fn regions(&self) -> Vec<Region>;
}

impl ReadOnlyMemory for Process {
    fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>> {
        Process::read(self, address, size)
    }

    fn read_into(&self, address: u64, buffer: &mut [u8]) -> io::Result<()> {
        Process::read_into(self, address, buffer)
    }

    fn region_at(&self, address: u64) -> Option<Region> {
        Process::region_at(self, address)
    }

    fn regions(&self) -> Vec<Region> {
        Process::regions(self)
    }
}

pub(crate) fn parade_parents(
    base: u64,
    data: &[u8],
    vtable: [u8; 8],
) -> impl Iterator<Item = u64> + '_ {
    let aligned_start = (8 - base % 8) as usize % 8;
    let (words, _) = data
        .get(aligned_start..)
        .unwrap_or_default()
        .as_chunks::<8>();
    // Only aligned vtable slots can begin an object. The fifth word is its
    // parent, so callers retain the rest of the header across chunk boundaries.
    words
        .windows(PARADE_HEADER_WORDS)
        .filter(move |header| header[0] == vtable)
        .map(|header| u64::from_le_bytes(header[4]))
}

pub(crate) fn read_bytes(
    memory: &dyn ReadOnlyMemory,
    address: u64,
    size: usize,
) -> Result<Vec<u8>> {
    if address == 0 || address > MAX_USER_ADDRESS {
        return Err(ScanError::Message(format!("非法读取地址 0x{address:X}")));
    }
    Ok(memory.read(address, size)?)
}

pub(crate) fn read_u64(memory: &dyn ReadOnlyMemory, address: u64) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(memory, address)?))
}

pub(crate) fn read_guid(memory: &dyn ReadOnlyMemory, address: u64) -> Result<[u8; 16]> {
    read_array(memory, address)
}

fn read_array<const N: usize>(memory: &dyn ReadOnlyMemory, address: u64) -> Result<[u8; N]> {
    if address == 0 || address > MAX_USER_ADDRESS {
        return Err(ScanError::Message(format!("非法读取地址 0x{address:X}")));
    }
    let mut bytes = [0; N];
    memory.read_into(address, &mut bytes)?;
    Ok(bytes)
}

pub(crate) fn region_ok(memory: &dyn ReadOnlyMemory, address: u64) -> bool {
    matches!(
        memory.region_at(address),
        Some(Region {
            state: MEM_COMMIT,
            kind: MEM_PRIVATE,
            protect,
            ..
        }) if protect == PAGE_READWRITE && protect & PAGE_GUARD == 0
    )
}

pub(crate) fn bounded_ascii(
    memory: &dyn ReadOnlyMemory,
    address: u64,
    limit: usize,
) -> Result<String> {
    let mut out = Vec::with_capacity(limit.min(256));
    while out.len() < limit {
        let at = address.saturating_add(out.len() as u64);
        let page_end = (at & !0xFFF).saturating_add(0x1000);
        let size = (limit - out.len())
            .min(32)
            .min((page_end.saturating_sub(at)) as usize);
        if size == 0 {
            return Err(ScanError::Message("ASCII 标识跨页异常".into()));
        }
        let data = read_bytes(memory, at, size)?;
        if let Some(nul) = data.iter().position(|byte| *byte == 0) {
            out.extend_from_slice(&data[..nul]);
            return String::from_utf8(out)
                .map_err(|_| ScanError::Message("ASCII 标识不是 UTF-8".into()));
        }
        out.extend_from_slice(&data);
    }
    Err(ScanError::Message("ASCII 标识未终止".into()))
}

pub(crate) fn read_cstring(
    memory: &dyn ReadOnlyMemory,
    address: u64,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::with_capacity(max.min(4096));
    while out.len() < max {
        let at = address.saturating_add(out.len() as u64);
        let Some(region) = memory.region_at(at) else {
            return Ok(None);
        };
        if region.state != MEM_COMMIT
            || region.kind != MEM_PRIVATE
            || region.protect != PAGE_READWRITE
            || region.protect & PAGE_GUARD != 0
        {
            return Ok(None);
        }
        let page_end = (at & !0xFFF).saturating_add(0x1000);
        let size = (max - out.len())
            .min((page_end.saturating_sub(at)) as usize)
            .min(0x1000);
        if size == 0 {
            return Ok(None);
        }
        let data = match memory.read(at, size) {
            Ok(data) => data,
            Err(_) => return Ok(None),
        };
        if let Some(nul) = data.iter().position(|byte| *byte == 0) {
            out.extend_from_slice(&data[..nul]);
            return Ok(Some(out));
        }
        out.extend_from_slice(&data);
    }
    Ok(None)
}

pub(crate) fn decode_text(raw: &[u8], encoding: &str) -> String {
    match encoding.to_ascii_lowercase().as_str() {
        "mbcs" | "gbk" | "gb18030" => encoding_rs::GBK.decode(raw).0.into_owned(),
        "utf8" | "utf-8" => String::from_utf8_lossy(raw).into_owned(),
        _ => String::from_utf8_lossy(raw).into_owned(),
    }
}
