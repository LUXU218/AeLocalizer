//! Process-lifetime named mutex keyed by DATA_ROOT, matching the Python guard
//! name so two implementations can never own the same runtime at once.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
    System::Threading::CreateMutexW,
};

pub struct NamedMutex {
    handles: Vec<HANDLE>,
}

// A Windows mutex handle is process-scoped, not thread-affine. Ownership is
// reserved by CreateMutexW and released by CloseHandle; moving the handle to
// the host thread is safe.
unsafe impl Send for NamedMutex {}

impl NamedMutex {
    /// Returns `None` when another new or legacy process owns the same DATA_ROOT.
    pub fn acquire(data_root: &Path) -> Option<Self> {
        let names = mutex_names(data_root);
        let mut handles = Vec::with_capacity(names.len());
        for name in names {
            let wide: Vec<u16> = OsString::from(name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                close_handles(&mut handles);
                return None;
            }
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe { CloseHandle(handle) };
                close_handles(&mut handles);
                return None;
            }
            handles.push(handle);
        }
        Some(Self { handles })
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        close_handles(&mut self.handles);
    }
}

fn close_handles(handles: &mut Vec<HANDLE>) {
    for handle in handles.drain(..) {
        if !handle.is_null() {
            unsafe { CloseHandle(handle) };
        }
    }
}

pub fn mutex_name(data_root: &Path) -> String {
    mutex_name_for_identity(&lock_identity(data_root))
}

fn mutex_name_for_identity(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(r"Global\AeLocalizerManagedGuard-{}", &hex[..24])
}

/// New canonical name first, then legacy names so old and new guards exclude
/// each other in both directions.
pub fn mutex_names(data_root: &Path) -> Vec<String> {
    let canonical = lock_identity(data_root);
    let mut identities = BTreeSet::new();
    for path in legacy_lock_paths(data_root) {
        identities.insert(path);
    }
    let mut names = vec![mutex_name_for_identity(&canonical)];
    for identity in identities {
        if identity != canonical {
            names.push(mutex_name_for_identity(&identity));
        }
    }
    names
}

/// Canonical DATA_ROOT identity shared with the Python guard mutex.
///
/// Both sides start from the OS absolute path (so relative segments, `.` and
/// `..` are resolved), normalize separators, strip trailing separators while
/// keeping drive and UNC share roots, and fold case. The same rule is
/// implemented in `runtime/managed_guard.py` and `core/engine.py`.
pub fn lock_identity(data_root: &Path) -> String {
    let absolute = std::path::absolute(data_root).unwrap_or_else(|_| PathBuf::from(data_root));
    canonical_lock_path(&absolute.to_string_lossy().replace('/', "\\"))
}

fn legacy_lock_paths(data_root: &Path) -> BTreeSet<String> {
    let absolute = std::path::absolute(data_root).unwrap_or_else(|_| PathBuf::from(data_root));
    let normalized = absolute.to_string_lossy().replace('/', "\\");
    let mut paths = BTreeSet::new();
    add_legacy_path_variants(&mut paths, &normalized);
    add_legacy_path_variants(&mut paths, &trim_trailing_keep_root(&normalized));
    paths
}

fn add_legacy_path_variants(paths: &mut BTreeSet<String>, path: &str) {
    let trimmed = path.trim_end_matches('\\');
    let mut bases = Vec::new();
    if trimmed.is_empty() {
        bases.push("\\".to_owned());
    } else if drive_root(trimmed) || unc_root(trimmed) {
        bases.push(format!("{trimmed}\\"));
    } else {
        bases.push(trimmed.to_owned());
        bases.push(format!("{trimmed}\\"));
    }
    for base in bases {
        paths.insert(base.clone());
        paths.insert(base.to_uppercase());
        paths.insert(base.to_lowercase());
    }
}

fn trim_trailing_keep_root(path: &str) -> String {
    let text = path.trim_end_matches('\\');
    if text.is_empty() {
        return "\\".to_owned();
    }
    let mut canonical = text.to_owned();
    if drive_root(text) || unc_root(text) {
        canonical.push('\\');
    }
    canonical
}

fn canonical_lock_path(path: &str) -> String {
    let text = path.trim_end_matches('\\');
    if text.is_empty() {
        return "\\".to_owned();
    }
    let mut canonical = text.to_owned();
    if drive_root(text) || unc_root(text) {
        canonical.push('\\');
    }
    canonical.to_lowercase()
}

fn drive_root(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn unc_root(text: &str) -> bool {
    if !text.starts_with(r"\\") || text.starts_with("\\\\?\\") || text.starts_with("\\\\.\\") {
        return false;
    }
    let mut parts = text[2..].split('\\').filter(|part| !part.is_empty());
    parts.next().is_some() && parts.next().is_some() && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn identity(path: &str) -> String {
        lock_identity(Path::new(path))
    }

    fn create_name(name: &str) -> HANDLE {
        let wide: Vec<u16> = OsString::from(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) }
    }

    #[test]
    fn same_data_root_is_single_instance() {
        let folder = tempdir().unwrap();
        let root = folder.path().join("config");
        let first = NamedMutex::acquire(&root);
        assert!(first.is_some());
        assert!(NamedMutex::acquire(&root).is_none());
        drop(first);
        assert!(NamedMutex::acquire(&root).is_some());
    }

    #[test]
    fn equivalent_forms_share_identity() {
        let expected = r"e:\ae\guard";
        for path in [
            r"E:\AE\guard",
            "E:\\AE\\guard\\",
            "E:/AE/guard/",
            r"E:\AE\.\guard",
            r"E:\AE\sub\..\guard",
            r"e:\ae\GUARD",
        ] {
            assert_eq!(identity(path), expected, "{path}");
        }
        assert_eq!(identity(r"E:\Ä"), identity(r"e:\ä"));
    }

    #[test]
    fn roots_keep_their_separator() {
        assert_eq!(identity("E:\\"), "e:\\");
        assert_eq!(identity("E:/"), "e:\\");
        assert_eq!(identity(r"\\server\share"), "\\\\server\\share\\");
        assert_eq!(identity("\\\\server\\share\\\\"), "\\\\server\\share\\");
        assert_eq!(identity(r"\\SERVER\Share\sub\.."), "\\\\server\\share\\");
        assert_ne!(identity(r"\\server\share"), identity(r"\\server\share\sub"));
    }

    #[test]
    fn different_roots_get_different_names() {
        let one = mutex_name(Path::new("C:/aelocalizer-fixtures/config-a"));
        let two = mutex_name(Path::new("C:/aelocalizer-fixtures/config-b"));
        assert_ne!(one, two);
        assert!(one.starts_with(r"Global\AeLocalizerManagedGuard-"));
        assert_eq!(one.len(), r"Global\AeLocalizerManagedGuard-".len() + 24);
        assert_eq!(
            mutex_name(Path::new(r"E:\AE\guard")),
            format!(
                r"Global\AeLocalizerManagedGuard-{}",
                "44242d4ad703c62770bb0c45"
            )
        );
        assert_eq!(
            mutex_name(Path::new(r"\\server\share")),
            format!(
                r"Global\AeLocalizerManagedGuard-{}",
                "af69ebc65f06522ece8ff99f"
            )
        );
    }

    #[test]
    fn legacy_names_cover_old_python_and_rust_spellings() {
        let names = mutex_names(Path::new(r"E:\AE\guard"));
        assert_eq!(names[0], mutex_name(Path::new(r"E:\AE\guard")));
        assert!(names.contains(&format!(
            r"Global\AeLocalizerManagedGuard-{}",
            "4ed169ac12ba19946c64c975"
        )));
        assert!(names.contains(&format!(
            r"Global\AeLocalizerManagedGuard-{}",
            "d7c31694e5ce8b77c6dabd64"
        )));
    }

    #[test]
    fn legacy_lock_blocks_new_acquire() {
        let folder = tempdir().unwrap();
        let root = folder.path().join("config");
        let legacy = mutex_names(&root)[1].clone();
        let held = create_name(&legacy);
        assert!(!held.is_null(), "could not create {legacy}");
        assert!(NamedMutex::acquire(&root).is_none());
        unsafe { CloseHandle(held) };
        assert!(NamedMutex::acquire(&root).is_some());
    }

    #[test]
    fn new_lock_holds_legacy_name() {
        let folder = tempdir().unwrap();
        let root = folder.path().join("config");
        let first = NamedMutex::acquire(&root).expect("acquire new guard lock");
        let legacy = mutex_names(&root)[1].clone();
        let blocked = create_name(&legacy);
        assert!(!blocked.is_null(), "could not create {legacy}");
        assert_eq!(
            unsafe { GetLastError() },
            ERROR_ALREADY_EXISTS,
            "new guard did not hold {legacy}"
        );
        unsafe { CloseHandle(blocked) };
        drop(first);
    }
}
