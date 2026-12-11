//! Filesystem primitives the durability path needs: directory copy, recursive
//! fsync, atomic file replace.
//!
//! These live in `kaus-ingest` because the WAL needs them, and `kaus-snapshot`
//! reuses them rather than growing a second copy. Nothing here is Kaus-specific.
//!
//! # What "atomic" means here
//!
//! A `rename(2)` within one filesystem is atomic with respect to other processes:
//! a reader sees either the old entry or the new one, never a half-built one.
//! It is *not* automatically durable — the rename can still be lost in a power
//! cut unless the containing directory is fsynced afterwards, and the file's own
//! contents must be fsynced *before* the rename or the directory entry can
//! survive while the data does not. Every helper below follows that order:
//! write, fsync file, rename, fsync directory.

use kaus_core::{KausError, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// fsync a directory so entries created or renamed inside it survive a crash.
///
/// Best-effort: some filesystems reject `fsync` on a directory descriptor. A
/// failure is logged and swallowed rather than failing the whole operation,
/// because the alternative — refusing to snapshot at all — is worse. On the
/// platforms Kaus targets (Linux, macOS) this does work.
pub fn fsync_dir(dir: &Path) {
    match File::open(dir) {
        Ok(f) => {
            if let Err(e) = f.sync_all() {
                tracing::debug!(dir = %dir.display(), error = %e, "directory fsync unsupported");
            }
        }
        Err(e) => {
            tracing::debug!(dir = %dir.display(), error = %e, "could not open directory to fsync")
        }
    }
}

/// fsync every regular file under `root`, then every directory, deepest first.
///
/// Used after building a snapshot out of store `persist` calls, because the
/// store implementations are not required to fsync what they write — the
/// `persist` contract in `kaus-core` says nothing about durability, so the
/// snapshotter takes responsibility for it.
pub fn fsync_tree(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let meta = fs::metadata(root)?;
    if meta.is_file() {
        File::open(root)?.sync_all()?;
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        fsync_tree(&entry.path())?;
    }
    fsync_dir(root);
    Ok(())
}

/// Recursive copy. Symlinks are not followed and are rejected: a snapshot that
/// points outside itself is not a snapshot.
pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ftype = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ftype.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if ftype.is_file() {
            fs::copy(&from, &to)?;
        } else {
            return Err(KausError::Storage(format!(
                "refusing to copy non-regular file {}",
                from.display()
            )));
        }
    }
    Ok(())
}

/// Replace `dst` wholesale with a copy of `src`.
///
/// Used on restore: the live store directories are scratch, rebuilt from the
/// snapshot, so they are removed first rather than merged into. Merging would
/// leave files from a *newer* state behind next to restored ones, which is the
/// exact inconsistency snapshots exist to prevent.
pub fn replace_dir(dst: &Path, src: &Path) -> Result<()> {
    if dst.exists() {
        fs::remove_dir_all(dst)?;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    copy_dir_all(src, dst)?;
    fsync_tree(dst)?;
    if let Some(parent) = dst.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

/// Write a file so a crash leaves either the old contents or the new ones.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp-write");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_then_replace_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/nested");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"alpha").unwrap();
        fs::write(tmp.path().join("src/top.txt"), b"top").unwrap();

        let dst = tmp.path().join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("stale.txt"), b"should not survive").unwrap();

        replace_dir(&dst, &tmp.path().join("src")).unwrap();
        assert_eq!(fs::read(dst.join("nested/a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(dst.join("top.txt")).unwrap(), b"top");
        assert!(
            !dst.join("stale.txt").exists(),
            "replace_dir must not merge"
        );
    }

    #[test]
    fn atomic_write_replaces_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("f.json");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert!(!p.with_extension("tmp-write").exists());
    }
}
