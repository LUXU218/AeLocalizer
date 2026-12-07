use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

pub(crate) fn lock_file(root: &Path, name: &str) -> io::Result<File> {
    fs::create_dir_all(root)?;
    // The lock file remains in place so every writer synchronizes on the same file.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(name))?;
    lock.lock()?;
    Ok(lock)
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut pending = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(parent)?;
    pending.write_all(data)?;
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    Ok(())
}
