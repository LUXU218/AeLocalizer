//! Minimal write-capable Win32 access for the E3.7b single-record test.
//!
//! The handle is opened with write rights only by this crate. Every write is
//! checked against a committed private PAGE_READWRITE region and is read back
//! byte-for-byte before it is reported as successful.

use std::{
    ffi::{OsStr, OsString, c_void},
    io,
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE},
    Globalization::GetACP,
    System::{
        Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory},
        Memory::{MEMORY_BASIC_INFORMATION, VirtualQueryEx},
        ProcessStatus::{K32EnumProcessModulesEx, K32GetModuleFileNameExW, LIST_MODULES_ALL},
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION,
            PROCESS_VM_READ, PROCESS_VM_WRITE, QueryFullProcessImageNameW,
        },
    },
};

pub const MAX_USER_ADDRESS: u64 = 0x7FFF_FFFF_FFFF;
pub const MEM_COMMIT: u32 = 0x1000;
pub const MEM_PRIVATE: u32 = 0x20000;
pub const PAGE_READWRITE: u32 = 0x04;
pub const PAGE_GUARD: u32 = 0x100;
const MAX_READ: usize = 64 << 20;
const MAX_WRITE: usize = 1 << 20;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteResult {
    Complete,
    Failed,
    Partial,
    Unknown,
}

impl WriteResult {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WriteAttempt {
    pub result: WriteResult,
    pub written: usize,
    pub detail: String,
}

impl WriteAttempt {
    pub fn complete(written: usize) -> Self {
        Self {
            result: WriteResult::Complete,
            written,
            detail: String::new(),
        }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            result: WriteResult::Failed,
            written: 0,
            detail: detail.into(),
        }
    }

    pub fn partial(written: usize, detail: impl Into<String>) -> Self {
        Self {
            result: WriteResult::Partial,
            written,
            detail: detail.into(),
        }
    }

    pub fn unknown(written: usize, detail: impl Into<String>) -> Self {
        Self {
            result: WriteResult::Unknown,
            written,
            detail: detail.into(),
        }
    }

    pub fn describe(&self) -> String {
        format!(
            "result={} written={} detail={}",
            self.result.label(),
            self.written,
            self.detail
        )
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub struct Process {
    pid: u32,
    image: PathBuf,
    creation_time: u64,
    handle: OwnedHandle,
}

impl Process {
    pub fn attach_ae_read(pid: u32) -> io::Result<Self> {
        Self::attach(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
    }

    pub fn attach_ae_write(pid: u32) -> io::Result<Self> {
        Self::attach(
            pid,
            PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION,
        )
    }

    fn attach(pid: u32, access: u32) -> io::Result<Self> {
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle(handle);
        let mut name = vec![0u16; 32768];
        let mut size = name.len() as u32;
        if unsafe { QueryFullProcessImageNameW(handle.0, 0, name.as_mut_ptr(), &mut size) } == 0 {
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
        if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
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
        if size == 0 {
            return Ok(Vec::new());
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
        let mut data = vec![0u8; size];
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle.0,
                address as *const c_void,
                data.as_mut_ptr().cast(),
                size,
                &mut got,
            )
        };
        if ok == 0 || got != size {
            return Err(io::Error::last_os_error());
        }
        Ok(data)
    }

    /// In-place write only inside one committed private PAGE_READWRITE region.
    pub fn write_exact(&self, address: u64, data: &[u8]) -> io::Result<()> {
        let attempt = self.write_attempt(address, data);
        if attempt.result == WriteResult::Complete {
            Ok(())
        } else {
            Err(io::Error::other(attempt.describe()))
        }
    }

    /// Write and report the actual Win32 outcome, including partial/unknown.
    pub fn write_attempt(&self, address: u64, data: &[u8]) -> WriteAttempt {
        if data.is_empty() || data.len() > MAX_WRITE {
            return WriteAttempt::failed("空写入或长度超出上限");
        }
        if address == 0
            || address > MAX_USER_ADDRESS
            || address.saturating_add(data.len() as u64) > MAX_USER_ADDRESS
        {
            return WriteAttempt::failed("非法写入地址");
        }
        let Some(region) = self.region_at(address) else {
            return WriteAttempt::failed("目标地址未映射");
        };
        if region.state != MEM_COMMIT || region.kind != MEM_PRIVATE {
            return WriteAttempt::failed("目标不是 committed 私有页");
        }
        if region.protect != PAGE_READWRITE || region.protect & PAGE_GUARD != 0 {
            return WriteAttempt::failed("目标不是可写 PAGE_READWRITE 页或带 PAGE_GUARD");
        }
        if address.saturating_add(data.len() as u64) > region.end() {
            return WriteAttempt::failed("写入跨页；拒绝分配或越界");
        }
        let mut got = 0usize;
        let ok = unsafe {
            WriteProcessMemory(
                self.handle.0,
                address as *const c_void,
                data.as_ptr().cast(),
                data.len(),
                &mut got,
            )
        };
        if ok == 0 || got != data.len() {
            let error = io::Error::last_os_error();
            let result = if got > 0 {
                WriteResult::Partial
            } else {
                WriteResult::Failed
            };
            return WriteAttempt {
                result,
                written: got,
                detail: format!("WriteProcessMemory: {error}"),
            };
        }
        match self.read(address, data.len()) {
            Ok(readback) if readback == data => WriteAttempt {
                result: WriteResult::Complete,
                written: got,
                detail: String::new(),
            },
            Ok(readback) => WriteAttempt {
                result: WriteResult::Unknown,
                written: got,
                detail: format!(
                    "写入后回读不一致: expected={} actual={}",
                    hex::encode(data),
                    hex::encode(readback)
                ),
            },
            Err(error) => WriteAttempt {
                result: WriteResult::Unknown,
                written: got,
                detail: format!("写入后回读失败: {error}"),
            },
        }
    }

    pub fn region_at(&self, address: u64) -> Option<Region> {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let written = unsafe {
            VirtualQueryEx(
                self.handle.0,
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

    pub fn modules(&self) -> io::Result<Vec<Module>> {
        let mut handles: Vec<HANDLE> = vec![std::ptr::null_mut(); 1024];
        let mut needed = 0u32;
        loop {
            let bytes = (handles.len() * size_of::<HANDLE>()) as u32;
            let ok = unsafe {
                K32EnumProcessModulesEx(
                    self.handle.0,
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
            handles.resize(count, std::ptr::null_mut());
        }
        let mut modules = Vec::with_capacity(handles.len());
        let mut name = vec![0u16; 32768];
        for base in handles {
            let length = unsafe {
                K32GetModuleFileNameExW(self.handle.0, base, name.as_mut_ptr(), name.len() as u32)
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

pub fn system_acp() -> u32 {
    unsafe { GetACP() }
}
