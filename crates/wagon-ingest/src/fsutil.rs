//! Filesystem primitives the durability path needs: directory copy, recursive
//! fsync, atomic file replace.
//!
//! These live in `wagon-ingest` because the WAL needs them, and `wagon-snapshot`
//! reuses them rather than growing a second copy. Nothing here is Wagon-specific.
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

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use wagon_core::{Result, WagonError};

/// Every fsync this crate issues goes through [`sync_file_data`],
/// [`sync_file_all`] or [`fsync_dir`], and each of them bumps one of these.
///
/// They exist so a test can assert that a [`crate::SyncPolicy`] *calls* fsync
/// rather than only claiming to. Be precise about what that proves: it proves
/// the call was made. It proves nothing about whether the drive honoured it —
/// a disk that lies about its write cache acknowledges an fsync it has not
/// completed, and no counter in this process can see that.
///
/// The counters are process-global and never reset, so a test must take a
/// delta and must serialise itself against any other test in the same binary
/// that syncs. The cost is one relaxed increment next to a device flush, which
/// is not measurable.
static FSYNC_FILES: AtomicU64 = AtomicU64::new(0);
static FSYNC_DIRS: AtomicU64 = AtomicU64::new(0);

/// How many file fsyncs this process has issued. See the note on the counters.
pub fn fsync_file_count() -> u64 {
    FSYNC_FILES.load(Ordering::Relaxed)
}

/// How many directory fsyncs this process has issued.
pub fn fsync_dir_count() -> u64 {
    FSYNC_DIRS.load(Ordering::Relaxed)
}

/// `sync_data` (`fdatasync`) on a file, counted.
///
/// Enough for an append-only log: `fdatasync` is specified to persist the
/// metadata needed to retrieve the data, which includes the new file length.
/// It skips only the metadata nothing depends on, such as mtime.
pub fn sync_file_data(f: &File) -> std::io::Result<()> {
    FSYNC_FILES.fetch_add(1, Ordering::Relaxed);
    f.sync_data()
}

/// `sync_all` on a file, counted.
pub fn sync_file_all(f: &File) -> std::io::Result<()> {
    FSYNC_FILES.fetch_add(1, Ordering::Relaxed);
    f.sync_all()
}

/// fsync a directory so entries created or renamed inside it survive a crash.
///
/// Best-effort: some filesystems reject `fsync` on a directory descriptor. A
/// failure is logged and swallowed rather than failing the whole operation,
/// because the alternative — refusing to snapshot at all — is worse. On the
/// platforms Wagon targets (Linux, macOS) this does work.
pub fn fsync_dir(dir: &Path) {
    FSYNC_DIRS.fetch_add(1, Ordering::Relaxed);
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
/// `persist` contract in `wagon-core` says nothing about durability, so the
/// snapshotter takes responsibility for it.
pub fn fsync_tree(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let meta = fs::metadata(root)?;
    if meta.is_file() {
        sync_file_all(&File::open(root)?)?;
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
            return Err(WagonError::Storage(format!(
                "refusing to copy non-regular file {}",
                from.display()
            )));
        }
    }
    Ok(())
}

/// Whether a file inside a Tantivy index directory is write-once.
///
/// Tantivy names every file of a segment `<32 hex>.<ext>`, writes it once and never
/// touches it again: a merge produces *new* segments and unlinks the old names. Those
/// files can therefore be hard-linked into a snapshot instead of copied, and the
/// snapshot's link keeps the data alive after the live index drops its own.
///
/// `meta.json` and `.managed.json` are the exception -- they are rewritten on every
/// commit, so a snapshot must own a separate copy of them. Anything this function is
/// not sure about is copied, which is always correct and merely slower.
fn is_write_once(name: &str) -> bool {
    // An HNSW graph is `<32 hex>.<field name>.hnsw`, beside the segment it was
    // built over. It is write-once for the same reason the segment is: the
    // segment's documents and their ids never change, so neither does a graph
    // over them, and the builder renames a finished file into place rather
    // than rewriting one. Without this case a snapshot copies every graph in
    // full, which at 768 dimensions is the largest thing in the directory.
    if let Some(rest) = name.strip_suffix(".hnsw") {
        return match rest.split_once('.') {
            Some((stem, field)) => {
                !field.is_empty() && stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
            }
            None => false,
        };
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) => {
            ext != "json" && stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
        }
        None => false,
    }
}

/// Copy a directory, hard-linking the files that are safe to share.
///
/// This is what makes snapshots incremental. A full copy of an index costs its whole
/// size every time and three retained snapshots cost three copies; linking means a
/// snapshot pays only for the segments that have actually changed since the last one,
/// which is the same thing OpenSearch's repositories do by de-duplicating segment
/// files.
///
/// Falls back to a copy whenever a link cannot be made -- most usually because the
/// destination is on another filesystem -- so behaviour is unchanged, just slower,
/// wherever linking is not available.
pub fn link_or_copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ftype = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ftype.is_dir() {
            link_or_copy_dir_all(&from, &to)?;
        } else if ftype.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_write_once(&name) && fs::hard_link(&from, &to).is_ok() {
                continue;
            }
            fs::copy(&from, &to)?;
        } else {
            return Err(WagonError::Storage(format!(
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
        sync_file_all(&f)?;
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

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn only_write_once_names_are_linkable() {
        let uuid = "fc8f3356600547b380502f5ee801f862";
        assert!(is_write_once(&format!("{uuid}.idx")));
        assert!(is_write_once(&format!("{uuid}.store")));
        assert!(is_write_once(&format!("{uuid}.term")));
        // Rewritten on every commit: a snapshot must own its own copy.
        assert!(!is_write_once("meta.json"));
        assert!(!is_write_once(".managed.json"));
        assert!(!is_write_once(&format!("{uuid}.json")));
        // Not a segment name at all.
        assert!(!is_write_once("README"));
        assert!(!is_write_once("short.idx"));
        assert!(!is_write_once(&format!("{}.idx", "z".repeat(32))));
        // A graph beside its segment: immutable for exactly as long as the
        // segment is, so linkable.
        assert!(is_write_once(&format!("{uuid}.embedding.hnsw")));
        // A build that was interrupted. Not linkable, and the sweep deletes
        // it anyway.
        assert!(!is_write_once(&format!("{uuid}.embedding.hnsw.building")));
        assert!(!is_write_once("whatever.embedding.hnsw"));
        assert!(!is_write_once(&format!("{uuid}.hnsw")));
    }

    #[test]
    fn a_snapshot_keeps_its_data_after_the_live_index_unlinks_a_segment() {
        // The property that makes linking safe to do at all: a merge deletes the
        // live *name*, not the bytes, so long as the snapshot still holds a link.
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let snap = dir.path().join("snap");
        fs::create_dir_all(&live).unwrap();
        let seg = format!("{}.store", "a".repeat(32));
        fs::write(live.join(&seg), b"segment payload").unwrap();
        fs::write(live.join("meta.json"), b"{\"v\":1}").unwrap();

        link_or_copy_dir_all(&live, &snap).unwrap();

        // What a merge does.
        fs::remove_file(live.join(&seg)).unwrap();
        // And what a commit does to the file we deliberately did not link.
        fs::write(live.join("meta.json"), b"{\"v\":2}").unwrap();

        assert_eq!(fs::read(snap.join(&seg)).unwrap(), b"segment payload");
        assert_eq!(
            fs::read(snap.join("meta.json")).unwrap(),
            b"{\"v\":1}",
            "meta.json is copied, so rewriting the live one must not reach the snapshot"
        );
    }
}
