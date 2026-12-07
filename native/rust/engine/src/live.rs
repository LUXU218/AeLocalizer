//! Live display-name slots in a running After Effects process.
//!
//! A parameter/effect stream caches its UTF-16 display name in an MSVC
//! `std::wstring` at `display_cache`. Rewriting that cache is visible on the
//! next paint, so no restart and no code patch are involved. Discovery is
//! anchored by names read from the FLT registry: find the UTF-16 copy in
//! writable memory, then validate the surrounding stream structure.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use windows_sys::Win32::System::Memory::MEM_COMMIT;

use crate::{
    Error, Result, display, profile,
    win::{self, Module, Process, Region},
};

/// AE 18.2/22.6/23.0 display-cache offset; newer builds use the profile value.
pub const DEFAULT_DISPLAY_OFFSET: u64 = 0xE8;
/// Effect/parade root vtable RVA measured on AE 22.6.
pub const DEFAULT_ROOT_VTABLE: u64 = 0x978F8;
pub const PF_NAME_OFFSET: u64 = 0x40;
pub const PF_NAME_SIZE: usize = 32;
pub const INLINE_CAPACITY: u64 = 7;
pub const MAX_NAME_UNITS: u64 = 512;
pub const CHUNK: usize = 8 << 20;
pub const MAX_PARADE_VECTOR: u64 = 8192 * 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotKind {
    Effect,
    Param,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub stream: u64,
    pub kind: SlotKind,
    pub pf_name: String,
    pub english: String,
    pub inline: bool,
    pub capacity: u64,
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub display_offset: u64,
    /// Absolute FLT/TDB code ranges; stream vtables must fall inside.
    pub code: Vec<(u64, u64)>,
    pub flt_base: u64,
    pub root_vtable: u64,
    pub group_vector: u64,
}

impl Layout {
    pub fn open(process: &Process, data_root: Option<&Path>) -> Result<Self> {
        let version = win::file_version(process.image())
            .ok_or_else(|| Error::Message("无法读取 AE 文件版本".into()))?;
        let modules = process.modules()?;
        let flt = find_module(&modules, "flt.dll")
            .ok_or_else(|| Error::Message("AE 尚未加载效果模块，请等待启动完成".into()))?;
        let digest = win::digest_file(&flt.path)?;
        let profile = profile::get_profile(&version, Some(&digest), data_root)?;
        let mut code = Vec::new();
        for name in ["flt.dll", "tdb.dll"] {
            let module = find_module(&modules, name)
                .ok_or_else(|| Error::Message(format!("AE 尚未加载 {name}，请等待启动完成")))?;
            let size = fs::metadata(&module.path)
                .map(|meta| meta.len())
                .unwrap_or(0x20_0000);
            code.push((module.base, module.base.saturating_add(size)));
        }
        Ok(Self {
            display_offset: if profile.display_cache == 0 {
                DEFAULT_DISPLAY_OFFSET
            } else {
                profile.display_cache
            },
            code,
            flt_base: flt.base,
            root_vtable: if profile.root_vtable == 0 {
                DEFAULT_ROOT_VTABLE
            } else {
                profile.root_vtable
            },
            group_vector: profile.group_vector,
        })
    }

    pub fn in_code(&self, value: u64) -> bool {
        self.code
            .iter()
            .any(|(start, end)| *start <= value && value < *end)
    }
}

fn find_module<'a>(modules: &'a [Module], name: &str) -> Option<&'a Module> {
    modules
        .iter()
        .find(|module| module.name.eq_ignore_ascii_case(name))
}

pub struct LiveSession<'a> {
    process: &'a Process,
    layout: Layout,
}

impl<'a> LiveSession<'a> {
    pub fn open(process: &'a Process, data_root: Option<&Path>) -> Result<Self> {
        Ok(Self {
            process,
            layout: Layout::open(process, data_root)?,
        })
    }

    pub fn from_layout(process: &'a Process, layout: Layout) -> Self {
        Self { process, layout }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Read a stream's current display name. Missing or invalid heads read as
    /// an empty string, matching the legacy scanner.
    pub fn read_display(&self, stream: u64) -> String {
        display::read_display(self.process, stream, self.layout.display_offset).unwrap_or_default()
    }

    /// Validate a known stream address and return its display slot.
    pub fn slot_from_stream(&self, stream: u64) -> Option<Slot> {
        let head = display::read_head(self.process, stream, self.layout.display_offset).ok()?;
        if head.size > MAX_NAME_UNITS {
            return None;
        }
        let vtable = self.process.read_u64(stream).ok()?;
        if !self.layout.in_code(vtable) {
            return None;
        }
        let english = self.read_display(stream);
        let pf_name = self.pf_name(stream);
        let inline = head.capacity < 8;
        let capacity = if inline {
            INLINE_CAPACITY
        } else {
            head.capacity.saturating_sub(1).min(MAX_NAME_UNITS)
        };
        Some(Slot {
            stream,
            kind: if pf_name.is_empty() {
                SlotKind::Effect
            } else {
                SlotKind::Param
            },
            pf_name,
            english,
            inline,
            capacity,
        })
    }

    /// A UTF-16 hit is a display name only when its head points back at the
    /// hit address (inline) or at a heap buffer starting there (long name).
    fn slot_at(&self, hit: u64) -> Option<Slot> {
        let offset = self.layout.display_offset;
        let stream = hit.checked_sub(offset)?;
        if stream <= 0x1_0000 {
            return None;
        }
        if display::read_head(self.process, stream, offset).is_err() {
            return None;
        }
        let head = display::read_head(self.process, stream, offset).ok()?;
        let inline = head.capacity < 8;
        let capacity = if inline {
            if hit != stream.checked_add(offset)? {
                return None;
            }
            INLINE_CAPACITY
        } else {
            if head.buffer != hit {
                return None;
            }
            head.capacity.saturating_sub(1).min(MAX_NAME_UNITS)
        };
        if head.size == 0 || head.size > MAX_NAME_UNITS {
            return None;
        }
        let vtable = self.process.read_u64(stream).ok()?;
        if !self.layout.in_code(vtable) {
            return None;
        }
        let pf_name = self.pf_name(stream);
        Some(Slot {
            stream,
            kind: if pf_name.is_empty() {
                SlotKind::Effect
            } else {
                SlotKind::Param
            },
            pf_name,
            english: String::new(),
            inline,
            capacity,
        })
    }

    fn pf_name(&self, stream: u64) -> String {
        let raw = self
            .process
            .read(stream.saturating_add(PF_NAME_OFFSET), PF_NAME_SIZE)
            .unwrap_or_default();
        let head = raw.split(|byte| *byte == 0).next().unwrap_or(&[]);
        head.iter().map(|byte| char::from(*byte)).collect()
    }

    /// Enumerate the roots held by a parade object's group vector.
    pub fn parade_roots(&self, parade: u64) -> Vec<u64> {
        if self.layout.group_vector == 0 {
            return Vec::new();
        }
        let Some(position) = parade.checked_add(self.layout.group_vector) else {
            return Vec::new();
        };
        let Ok(head) = self.process.read(position, 16) else {
            return Vec::new();
        };
        let begin = u64::from_le_bytes(head[0..8].try_into().expect("eight bytes"));
        let end = u64::from_le_bytes(head[8..16].try_into().expect("eight bytes"));
        if begin == 0 || end <= begin || (end - begin) % 8 != 0 {
            return Vec::new();
        }
        let span = end - begin;
        if span > MAX_PARADE_VECTOR {
            return Vec::new();
        }
        let Ok(raw) = self.process.read(begin, span as usize) else {
            return Vec::new();
        };
        let expected = self.layout.flt_base.saturating_add(self.layout.root_vtable);
        let mut roots = Vec::new();
        for chunk in raw.as_chunks::<8>().0 {
            let root = u64::from_le_bytes(*chunk);
            if root == 0 || self.process.read_u64(root).ok() != Some(expected) {
                continue;
            }
            if self.process.read_u64(root + 32).ok() != Some(parade)
                && self.slot_from_stream(root).is_none()
            {
                continue;
            }
            roots.push(root);
        }
        roots
    }

    pub fn slots_from_roots(&self, roots: &[u64]) -> Vec<Slot> {
        let mut seen = HashSet::new();
        let mut slots = Vec::new();
        for root in roots {
            if !seen.insert(*root) {
                continue;
            }
            if let Some(slot) = self.slot_from_stream(*root) {
                slots.push(slot);
            }
        }
        slots
    }

    /// Scan every writable committed region for UTF-16 copies of `names`.
    pub fn find<S: AsRef<str>>(&self, names: &[S]) -> Result<Vec<Slot>> {
        let regions = self.process.regions();
        self.find_within(names, &regions)
    }

    /// Testable variant restricted to an explicit region list.
    pub fn find_within<S: AsRef<str>>(&self, names: &[S], regions: &[Region]) -> Result<Vec<Slot>> {
        let patterns: Vec<&str> = names
            .iter()
            .map(AsRef::as_ref)
            .filter(|name| {
                let units = name.encode_utf16().count() as u64;
                (2..=MAX_NAME_UNITS).contains(&units)
            })
            .collect();
        let Some(trie) = NameTrie::new(&patterns) else {
            return Ok(Vec::new());
        };
        let mut hits: Vec<(u64, String)> = Vec::new();
        let mut seen_hits = HashSet::new();
        for region in scan_regions(regions) {
            let mut offset = 0u64;
            while offset < region.size as u64 {
                let length = CHUNK.min(region.size - offset as usize);
                let Ok(data) = self.process.read(region.base + offset, length) else {
                    offset += length as u64;
                    continue;
                };
                trie.scan(&data, region.base + offset, |address, text| {
                    if seen_hits.insert(address) {
                        hits.push((address, text.to_owned()));
                    }
                });
                offset += length as u64;
            }
        }
        let offset = self.layout.display_offset;
        let mut found: Vec<Slot> = Vec::new();
        let mut found_streams = HashSet::new();
        let mut missed: HashMap<u64, String> = HashMap::new();
        for (hit, english) in hits {
            match self.slot_at(hit) {
                Some(mut slot) => {
                    if found_streams.insert(slot.stream) {
                        slot.english = english;
                        found.push(slot);
                    }
                }
                None => {
                    if english.encode_utf16().count() as u64 > INLINE_CAPACITY {
                        missed.insert(hit, english);
                    }
                }
            }
        }
        if !missed.is_empty() {
            let targets: HashSet<u64> = missed.keys().copied().collect();
            for (head, target) in pointers_to(self.process, &targets, regions) {
                let Some(english) = missed.get(&target) else {
                    continue;
                };
                let Some(stream) = head.checked_sub(offset) else {
                    continue;
                };
                if stream <= 0x1_0000 || found_streams.contains(&stream) {
                    continue;
                }
                let Some(slot) = self.slot_from_stream(stream) else {
                    continue;
                };
                if slot.inline || slot.english != *english {
                    continue;
                }
                found_streams.insert(stream);
                let mut slot = slot;
                slot.english = english.clone();
                found.push(slot);
            }
        }
        Ok(found)
    }

    /// Overwrite a display cache and synchronise `_Mysize`.
    pub fn write_slot(&self, slot: &Slot, value: &str) -> Result<()> {
        let units: Vec<u16> = value.encode_utf16().collect();
        if units.is_empty() {
            return Err(Error::WriteRejected("译名不能为空"));
        }
        if units.len() as u64 > slot.capacity {
            return Err(Error::WriteRejected("译名超出显示容量"));
        }
        let head = display::read_head(self.process, slot.stream, self.layout.display_offset)?;
        let inline = head.capacity < 8;
        if inline != slot.inline {
            return Err(Error::WriteRejected("显示名缓存布局已变化"));
        }
        let position = slot
            .stream
            .checked_add(self.layout.display_offset)
            .ok_or(Error::InvalidAddress(slot.stream))?;
        let target = if inline { position } else { head.buffer };
        let mut payload = Vec::with_capacity(units.len() * 2 + 2);
        for unit in &units {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.extend_from_slice(&0u16.to_le_bytes());
        self.process.write_committed(target, &payload)?;
        self.process.write_committed(
            position + display::SIZE_OFFSET,
            &(units.len() as u64).to_le_bytes(),
        )?;
        Ok(())
    }
}

fn scan_regions(regions: &[Region]) -> impl Iterator<Item = &Region> {
    regions.iter().filter(|region| {
        region.state == MEM_COMMIT
            && region.writable()
            && matches!(region.protect & 0xFF, 0x04 | 0x08 | 0x40)
    })
}

fn pointers_to(process: &Process, targets: &HashSet<u64>, regions: &[Region]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for region in scan_regions(regions) {
        let mut offset = 0u64;
        while offset < region.size as u64 {
            let length = CHUNK.min(region.size - offset as usize);
            let Ok(data) = process.read(region.base + offset, length) else {
                offset += length as u64;
                continue;
            };
            let usable = data.len() - (data.len() % 8);
            for (index, chunk) in data[..usable].as_chunks::<8>().0.iter().enumerate() {
                let value = u64::from_le_bytes(*chunk);
                if targets.contains(&value) {
                    out.push((region.base + offset + (index * 8) as u64, value));
                }
            }
            offset += length as u64;
        }
    }
    out
}

struct TrieNode {
    children: HashMap<u16, usize>,
    terminal: Option<usize>,
}

struct NameTrie {
    nodes: Vec<TrieNode>,
    texts: Vec<String>,
}

impl NameTrie {
    fn new(names: &[&str]) -> Option<Self> {
        let mut nodes = vec![TrieNode {
            children: HashMap::new(),
            terminal: None,
        }];
        let mut texts: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for name in names {
            if !seen.insert(*name) {
                continue;
            }
            let units: Vec<u16> = name.encode_utf16().collect();
            if units.len() < 2 || units.len() as u64 > MAX_NAME_UNITS {
                continue;
            }
            let index = texts.len();
            texts.push((*name).to_owned());
            let mut node = 0usize;
            for unit in units {
                node = match nodes[node].children.get(&unit) {
                    Some(next) => *next,
                    None => {
                        let next = nodes.len();
                        nodes.push(TrieNode {
                            children: HashMap::new(),
                            terminal: None,
                        });
                        nodes[node].children.insert(unit, next);
                        next
                    }
                };
            }
            nodes[node].terminal = Some(index);
        }
        if texts.is_empty() {
            return None;
        }
        Some(Self { nodes, texts })
    }

    fn scan(&self, data: &[u8], base: u64, mut emit: impl FnMut(u64, &str)) {
        let mut position = 0usize;
        while position + 2 <= data.len() {
            let unit = u16::from_le_bytes([data[position], data[position + 1]]);
            let Some(&first) = self.nodes[0].children.get(&unit) else {
                position += 1;
                continue;
            };
            let mut node = first;
            let mut depth = 1usize;
            let mut best = self.nodes[node].terminal.map(|index| (depth, index));
            loop {
                let next = position + depth * 2;
                if next + 2 > data.len() {
                    break;
                }
                let next_unit = u16::from_le_bytes([data[next], data[next + 1]]);
                let Some(&child) = self.nodes[node].children.get(&next_unit) else {
                    break;
                };
                node = child;
                depth += 1;
                if let Some(index) = self.nodes[node].terminal {
                    best = Some((depth, index));
                }
                if depth as u64 >= MAX_NAME_UNITS {
                    break;
                }
            }
            match best {
                Some((units, index)) => {
                    emit(base + position as u64, &self.texts[index]);
                    position += units * 2;
                }
                None => position += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::{Process, own_pid};
    use windows_sys::Win32::System::Memory::{MEM_PRIVATE, PAGE_READWRITE};

    fn put_u64(block: &mut [u8], offset: usize, value: u64) {
        block[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn put_display(block: &mut [u8], head: usize, buffer: &[u16], size: u64, capacity: u64) {
        for (index, unit) in buffer.iter().enumerate() {
            block[head + index * 2..head + index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        put_u64(block, head + display::SIZE_OFFSET as usize, size);
        put_u64(block, head + display::CAPACITY_OFFSET as usize, capacity);
    }

    fn utf16(text: &str) -> Vec<u16> {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        units
    }

    fn fixture() -> (Vec<u8>, Process, Layout) {
        let mut block = vec![0u8; 0x4000];
        let base = block.as_ptr() as u64;
        let layout = Layout {
            display_offset: DEFAULT_DISPLAY_OFFSET,
            code: vec![(base, base + 0x4000)],
            flt_base: base,
            root_vtable: 0x1000,
            group_vector: 0x80,
        };
        // Inline "Blur" param stream at 0x200 with a PF name.
        put_u64(&mut block, 0x200, base + 0x1000);
        block[0x240..0x249].copy_from_slice(b"Run Size\0");
        put_display(&mut block, 0x2E8, &utf16("Blur"), 4, 7);
        // Long "BCC Unsharp Mask" effect stream at 0x500.
        put_u64(&mut block, 0x500, base + 0x1000);
        put_display(&mut block, 0x5E8, &utf16("BCC Unsharp Mask"), 16, 24);
        put_u64(&mut block, 0x5E8, base + 0x2000);
        for (index, unit) in utf16("BCC Unsharp Mask").iter().enumerate() {
            block[0x2000 + index * 2..0x2000 + index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        // Parade at 0x800 whose vector holds a root at 0x1000.
        put_u64(&mut block, 0x880, base + 0x3000);
        put_u64(&mut block, 0x888, base + 0x3008);
        put_u64(&mut block, 0x3000, base + 0x1000);
        put_u64(&mut block, 0x1000, base + 0x1000);
        put_u64(&mut block, 0x1020, base + 0x800);
        let process = Process::open(own_pid(), true).unwrap();
        (block, process, layout)
    }

    fn region(block: &[u8]) -> Region {
        Region {
            base: block.as_ptr() as u64,
            size: block.len(),
            state: MEM_COMMIT,
            protect: PAGE_READWRITE,
            kind: MEM_PRIVATE,
        }
    }

    #[test]
    fn finds_inline_and_long_names_and_reads_parade_roots() {
        let (block, process, layout) = fixture();
        let base = block.as_ptr() as u64;
        let session = LiveSession::from_layout(&process, layout);
        let regions = [region(&block)];
        let slots = session
            .find_within(&["Blur", "BCC Unsharp Mask"], &regions)
            .unwrap();
        assert_eq!(slots.len(), 2);
        let inline = slots
            .iter()
            .find(|slot| slot.stream == base + 0x200)
            .unwrap();
        assert_eq!(inline.english, "Blur");
        assert_eq!(inline.kind, SlotKind::Param);
        assert_eq!(inline.pf_name, "Run Size");
        assert!(inline.inline);
        let long = slots
            .iter()
            .find(|slot| slot.stream == base + 0x500)
            .unwrap();
        assert_eq!(long.english, "BCC Unsharp Mask");
        assert_eq!(long.kind, SlotKind::Effect);
        assert!(!long.inline);
        assert_eq!(session.parade_roots(base + 0x800), vec![base + 0x1000]);
        assert_eq!(
            session
                .slots_from_roots(&[base + 0x1000])
                .iter()
                .map(|slot| slot.stream)
                .collect::<Vec<_>>(),
            vec![base + 0x1000]
        );
    }

    #[test]
    fn writes_display_names_and_keeps_the_size_field_in_sync() {
        let (block, process, layout) = fixture();
        let base = block.as_ptr() as u64;
        let session = LiveSession::from_layout(&process, layout);
        let regions = [region(&block)];
        let slots = session.find_within(&["Blur"], &regions).unwrap();
        session.write_slot(&slots[0], "模糊").unwrap();
        assert_eq!(session.read_display(base + 0x200), "模糊");
        let head = display::read_head(&process, base + 0x200, DEFAULT_DISPLAY_OFFSET).unwrap();
        assert_eq!(head.size, 2);
        let error = session
            .write_slot(&slots[0], "超出容量超出容量超出容量")
            .unwrap_err();
        assert!(error.to_string().contains("显示容量"));
    }

    #[test]
    fn long_names_need_a_matching_heap_buffer() {
        let (block, process, layout) = fixture();
        let base = block.as_ptr() as u64;
        let session = LiveSession::from_layout(&process, layout);
        let regions = [region(&block)];
        let slots = session
            .find_within(&["BCC Unsharp Mask"], &regions)
            .unwrap();
        assert_eq!(slots.len(), 1);
        session.write_slot(&slots[0], "BCC 模糊").unwrap();
        assert_eq!(session.read_display(base + 0x500), "BCC 模糊");
        let head = display::read_head(&process, base + 0x500, DEFAULT_DISPLAY_OFFSET).unwrap();
        assert_eq!(head.buffer, base + 0x2000);
        assert_eq!(head.size, 6);
    }
}
