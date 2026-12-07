use std::{
    env, fs,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

pub const LEGACY_PROFILE: &str = "AeLocalizer";
pub const RUST_PROFILE: &str = "AeLocalizer-Rust";

pub fn local_app_data() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(env::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn override_root() -> Option<PathBuf> {
    let override_root = env::var("AELOC_DATA_ROOT").unwrap_or_default();
    let override_root = override_root.trim();
    (!override_root.is_empty()).then(|| PathBuf::from(override_root))
}

pub fn is_rust_portable(exe: &Path) -> bool {
    exe.parent()
        .is_some_and(|folder| folder.join("resources/rust-portable").is_file())
}

pub fn data_root() -> PathBuf {
    if let Some(root) = override_root() {
        return root;
    }
    if env::current_exe().is_ok_and(|exe| is_rust_portable(&exe)) {
        return local_app_data().join(RUST_PROFILE);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(folder) = exe.parent()
        && folder.join("resources/rust-preview").is_file()
    {
        return local_app_data().join("AeLocalizer-RustPreview");
    }
    local_app_data().join(LEGACY_PROFILE)
}

pub fn scope_id(data_root: &Path) -> String {
    let normalized = canonical_with_missing_tail(data_root);
    let normalized = normalized.to_string_lossy();
    #[cfg(windows)]
    let normalized = {
        let ordinary = if let Some(unc) = normalized.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            normalized
                .strip_prefix(r"\\?\")
                .unwrap_or(&normalized)
                .to_owned()
        };
        ordinary.replace('/', "\\").to_lowercase()
    };
    hex::encode(Sha256::digest(normalized.as_bytes()))[..32].to_owned()
}

pub fn canonical_with_missing_tail(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for ancestor in absolute.ancestors() {
        if let Ok(base) = fs::canonicalize(ancestor)
            && let Ok(tail) = absolute.strip_prefix(ancestor)
        {
            let mut resolved = base;
            for component in tail.components() {
                match component {
                    std::path::Component::ParentDir => {
                        resolved.pop();
                    }
                    std::path::Component::Normal(name) => resolved.push(name),
                    _ => {}
                }
            }
            return resolved;
        }
    }
    absolute
}
