//! Writing files so that a power cut leaves what was there or what replaced it.
//!
//! A rename is atomic to other processes and durable to nobody. The new
//! contents have to be synced before it, or the name can reach the disk ahead
//! of the bytes and come back over an empty file; the directory has to be
//! synced after it, or the rename itself is lost. The same goes for a
//! directory: one that was created and never recorded in its parent takes
//! every file in it along, synced or not.
//!
//! It is here, and not beside the write log where the rest of this lives,
//! because the schema registry needs it and the write log depends on that.

use crate::Result;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;

/// Sync a directory, so that names created in or moved into it survive.
///
/// Best-effort: some filesystems refuse to sync a directory at all, and
/// refusing to run on those is worse than the risk.
pub fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Replace a file, leaving the old contents or the new ones and never part of
/// either.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp-write");
    let written = File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = written {
        // On a full disk, what was written of it is space somebody needs.
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

/// [`std::fs::create_dir_all`], with every directory it makes recorded in the
/// one above it before this returns.
pub fn create_dir_all(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = dir.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        create_dir_all(parent)?;
    }
    match fs::create_dir(dir) {
        // Another thread's; it is there, which is what was asked for.
        Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.is_dir() => {}
        other => other?,
    }
    if let Some(parent) = parent {
        sync_dir(parent);
    }
    Ok(())
}

/// Read a file this server wrote for itself, if there is one.
///
/// One that does not parse is set aside under another name and reported. Read
/// as empty instead, it would be overwritten by the next change to it, and
/// whatever could have been recovered from it would be gone.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| {
        let aside = path.with_extension("unreadable");
        let kept = match fs::rename(path, &aside) {
            Ok(()) => format!("it was moved to {}", aside.display()),
            Err(e) => format!("and it could not be moved aside: {e}"),
        };
        crate::WagonError::Storage(format!("{} is damaged ({e}); {kept}", path.display()))
    })
}

/// Remove a file, if it is there.
pub fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

/// Remove a directory and everything in it, if it is there.
pub fn remove_dir_all(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    if let Some(parent) = dir.parent() {
        sync_dir(parent);
    }
    Ok(())
}
