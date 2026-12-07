//! Minimal read-only Win32 process access for the E3.7a scanner.
//!
//! This module intentionally has no write API. It opens AE with
//! `PROCESS_QUERY_INFORMATION | PROCESS_VM_READ` and only exposes reads,
//! module enumeration and VirtualQueryEx metadata.

use std::{
    ffi::{OsStr, OsString, c_void},
    io::{self, Read},
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::{
        Diagnostics::Debug::ReadProcessMemory,
        Memory::{MEMORY_BASIC_INFORMATION, VirtualQueryEx},
        ProcessStatus::{K32EnumProcessModulesEx, K32GetModuleFileNameExW, LIST_MODULES_ALL},
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
            QueryFullProcessImageNameW,
        },
    },
};

pub const MAX_USER_ADDRESS: u64 = 0x7FFF_FFFF_FFFF;
const MAX_READ: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub base: u64,
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub base: u64,
    pub size: usize,
    pub state: u32,
    pub protect: u32,
    pub kind: u32,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.base.saturating_add(self.size as u64)
    }
}

pub struct Process {
    pid: u32,
    image: PathBuf,
    creation_time: u64,
    handle: OwnedHandle,
}

impl Process {
    /// Opens an AfterFX.exe process with read-only access.
    pub fn attach_ae(pid: u32) -> io::Result<Self> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut name = vec![0u16; 32768];
        let mut size = name.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(handle.as_raw_handle(), 0, name.as_mut_ptr(), &mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let image = PathBuf::from(OsString::from_wide(&name[..size as usize]));
        if !image
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("AfterFX.exe"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "目标不是 AfterFX.exe",
            ));
        }
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let creation_time =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Ok(Self {
            pid,
            image,
            creation_time,
            handle,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn image(&self) -> &Path {
        &self.image
    }

    pub fn creation_time(&self) -> u64 {
        self.creation_time
    }

    pub fn read(&self, address: u64, size: usize) -> io::Result<Vec<u8>> {
        Self::validate_read(address, size)?;
        let mut data = vec![0u8; size];
        self.read_validated(address, &mut data)?;
        Ok(data)
    }

    pub(crate) fn read_into(&self, address: u64, data: &mut [u8]) -> io::Result<()> {
        Self::validate_read(address, data.len())?;
        self.read_validated(address, data)
    }

    fn validate_read(address: u64, size: usize) -> io::Result<()> {
        if size == 0 {
            return Ok(());
        }
        if size > MAX_READ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "读取长度超出上限",
            ));
        }
        if address == 0
            || address > MAX_USER_ADDRESS
            || address.saturating_add(size as u64) > MAX_USER_ADDRESS
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "非法读取地址"));
        }
        Ok(())
    }

    fn read_validated(&self, address: u64, data: &mut [u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle.as_raw_handle(),
                address as *const c_void,
                data.as_mut_ptr().cast(),
                data.len(),
                &mut got,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if got != data.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    pub fn region_at(&self, address: u64) -> Option<Region> {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let written = unsafe {
            VirtualQueryEx(
                self.handle.as_raw_handle(),
                address as *const c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        (written != 0).then_some(Region {
            base: info.BaseAddress as u64,
            size: info.RegionSize,
            state: info.State,
            protect: info.Protect,
            kind: info.Type,
        })
    }

    pub fn regions(&self) -> Vec<Region> {
        let mut out = Vec::new();
        let mut address = 0u64;
        while address < MAX_USER_ADDRESS {
            let Some(region) = self.region_at(address) else {
                break;
            };
            if region.size == 0 {
                break;
            }
            let next = region.end();
            out.push(region);
            if next <= address || out.len() >= 1_000_000 {
                break;
            }
            address = next;
        }
        out
    }

    pub fn modules(&self) -> io::Result<Vec<Module>> {
        let mut handles: Vec<HANDLE> = vec![ptr::null_mut(); 1024];
        let mut needed = 0u32;
        loop {
            let bytes = (handles.len() * size_of::<HANDLE>()) as u32;
            let ok = unsafe {
                K32EnumProcessModulesEx(
                    self.handle.as_raw_handle(),
                    handles.as_mut_ptr(),
                    bytes,
                    &mut needed,
                    LIST_MODULES_ALL,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let count = needed as usize / size_of::<HANDLE>();
            if count <= handles.len() {
                handles.truncate(count);
                break;
            }
            if count > 100_000 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "模块数量异常"));
            }
            handles.resize(count, ptr::null_mut());
        }
        let mut modules = Vec::with_capacity(handles.len());
        let mut name = vec![0u16; 32768];
        for base in handles {
            let length = unsafe {
                K32GetModuleFileNameExW(
                    self.handle.as_raw_handle(),
                    base,
                    name.as_mut_ptr(),
                    name.len() as u32,
                )
            };
            if length == 0 {
                continue;
            }
            let path = PathBuf::from(OsString::from_wide(&name[..length as usize]));
            let module_name = path
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned();
            modules.push(Module {
                base: base as usize as u64,
                name: module_name,
                path,
            });
        }
        Ok(modules)
    }
}

pub fn digest_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}
