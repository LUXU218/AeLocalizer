//! AeLocalizer dictionary services.
//!
//! The store and pack formats can be used directly by a standalone Rust process.
//! Callers can serialize store snapshots and operation results for the desktop UI.

mod legacy;
mod pack;
mod store;

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub use legacy::{LayerEntries, LegacyKeys, load_legacy_layer, read_legacy_dict, write_legacy_dat};
pub use pack::{DictPack, PackBuildOptions, build_pack, read_pack, write_pack};
pub use store::{
    AutoBatch, AutoHistoryRow, AutoKind, AutoRow, DictStore, ImportPreview, Layer, PackInfo,
    Resolution,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),
    #[error("{0}")]
    Pack(String),
    #[error("{0}")]
    State(&'static str),
    #[error("磁盘上的词典已发生更改，请重新加载后重试")]
    ConcurrentUpdate,
    #[error("{path}: {reason}")]
    Legacy { path: PathBuf, reason: &'static str },
}

pub type Result<T> = std::result::Result<T, Error>;

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = parent_directory(path);
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
