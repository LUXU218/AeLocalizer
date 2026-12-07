//! MSVC `std::wstring` display-name caches inside AE parameter streams.
//!
//! The engine rewrites only the display cache and synchronises `_Mysize`;
//! it never renames registry entries or patches code.

use crate::{Error, Result, text, win::Process};

pub const HEAD_SIZE: usize = 0x20;
pub const SIZE_OFFSET: u64 = 0x10;
pub const CAPACITY_OFFSET: u64 = 0x18;
pub const INLINE_CAPACITY: u64 = 7;
pub const MAX_NAME_UNITS: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayHead {
    pub buffer: u64,
    pub size: u64,
    pub capacity: u64,
}

impl DisplayHead {
    pub fn inline(&self) -> bool {
        self.capacity <= INLINE_CAPACITY
    }
}

fn head_address(stream: u64, offset: u64) -> Result<u64> {
    stream
        .checked_add(offset)
        .ok_or(Error::InvalidAddress(stream))
}

pub fn read_head(process: &Process, stream: u64, offset: u64) -> Result<DisplayHead> {
    let head = process.read(head_address(stream, offset)?, HEAD_SIZE)?;
    let size = SIZE_OFFSET as usize;
    let capacity = CAPACITY_OFFSET as usize;
    Ok(DisplayHead {
        buffer: u64::from_le_bytes(head[0..8].try_into().expect("eight bytes")),
        size: u64::from_le_bytes(head[size..size + 8].try_into().expect("eight bytes")),
        capacity: u64::from_le_bytes(
            head[capacity..capacity + 8]
                .try_into()
                .expect("eight bytes"),
        ),
    })
}

pub fn read_display(process: &Process, stream: u64, offset: u64) -> Result<String> {
    let head = read_head(process, stream, offset)?;
    if head.size == 0 || head.size > MAX_NAME_UNITS {
        return Ok(String::new());
    }
    if head.capacity > 4096 {
        return Err(Error::Message("显示名缓存参数异常，已停止".into()));
    }
    let address = if head.inline() {
        head_address(stream, offset)?
    } else {
        head.buffer
    };
    let raw = process.read(address, (head.size * 2) as usize)?;
    Ok(text::decode_utf16le(&raw))
}

/// Write a translated display name and synchronise `_Mysize`.
pub fn write_display(process: &Process, stream: u64, offset: u64, value: &str) -> Result<()> {
    let head = read_head(process, stream, offset)?;
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.is_empty() {
        return Err(Error::WriteRejected("译名不能为空"));
    }
    if units.len() as u64 > head.capacity {
        return Err(Error::WriteRejected("译名超出显示容量"));
    }
    let address = head_address(stream, offset)?;
    let target = if head.inline() { address } else { head.buffer };
    let mut payload = Vec::with_capacity(units.len() * 2 + 2);
    for unit in &units {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload.extend_from_slice(&0u16.to_le_bytes());
    process.write_exact(target, &payload)?;
    process.write_exact(address + SIZE_OFFSET, &(units.len() as u64).to_le_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::{Process, own_pid};

    fn put_u64(block: &mut [u8], offset: usize, value: u64) {
        block[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn reads_and_writes_inline_display_names() {
        let mut head = vec![0u8; HEAD_SIZE];
        for (index, unit) in "Blur".encode_utf16().enumerate() {
            head[index * 2..index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        put_u64(&mut head, 0x10, 4);
        put_u64(&mut head, 0x18, 7);
        let process = Process::open(own_pid(), true).unwrap();
        let address = head.as_ptr() as u64;
        assert_eq!(read_display(&process, address, 0).unwrap(), "Blur");
        write_display(&process, address, 0, "模糊").unwrap();
        assert_eq!(read_display(&process, address, 0).unwrap(), "模糊");
        assert_eq!(u64::from_le_bytes(head[0x10..0x18].try_into().unwrap()), 2);
    }

    #[test]
    fn reads_and_writes_heap_display_names() {
        let mut buffer: Vec<u16> = "Glow\0".encode_utf16().collect();
        buffer.resize(16, 0);
        let mut head = vec![0u8; HEAD_SIZE];
        put_u64(&mut head, 0, buffer.as_ptr() as u64);
        put_u64(&mut head, 0x10, 4);
        put_u64(&mut head, 0x18, 8);
        let process = Process::open(own_pid(), true).unwrap();
        let address = head.as_ptr() as u64;
        assert_eq!(read_display(&process, address, 0).unwrap(), "Glow");
        write_display(&process, address, 0, "辉光").unwrap();
        assert_eq!(read_display(&process, address, 0).unwrap(), "辉光");
    }

    #[test]
    fn rejects_names_longer_than_the_cache() {
        let mut head = vec![0u8; HEAD_SIZE];
        put_u64(&mut head, 0x18, 2);
        let process = Process::open(own_pid(), true).unwrap();
        let address = head.as_ptr() as u64;
        let error = write_display(&process, address, 0, "超出容量").unwrap_err();
        assert!(error.to_string().contains("显示容量"));
    }
}
