//! Separating *visible* from *durable*.
//!
//! A Tantivy commit does two jobs at once. It seals the in-memory segments and
//! republishes `meta.json`, which is what makes documents findable; and it
//! `fdatasync`s every file it wrote and then the directory, which is what makes
//! them survive a power cut. Wagon needs the first job once a second so that
//! writes become searchable, and at sixteen shards that is sixteen device
//! flushes a second buying durability that the write-ahead log has already
//! bought. Lucene splits the two — `refresh` makes documents visible, `flush`
//! makes them durable and is rare — which is why OpenSearch's indexing rate
//! does not move with the shard count and Wagon's does.
//!
//! This module is the split. [`Durability::OnDemand`] wraps the `MmapDirectory`
//! in one that skips every fsync, so a commit costs what sealing the segments
//! costs and nothing more.
//!
//! # What that gives up, and what pays for it
//!
//! An unsynced commit can leave the directory in a state no Tantivy can open.
//! It is not merely "the newest documents are missing": `meta.json` is renamed
//! into place without its bytes being on the platter, a merge deletes the
//! segments it consumed while the merged segment is still only in the page
//! cache, and after a power cut the directory can reference files that are
//! absent, short, or zero-filled. A torn index is a node that does not boot,
//! which is worse than a node that boots a second behind.
//!
//! So the directory is declared untrustworthy for exactly as long as it may be
//! torn, and the declaration is on the disk rather than in anybody's head. In
//! [`Durability::OnDemand`] a marker file — `<name>.unsynced`, a sibling of the
//! index directory — is created and fsynced **before Tantivy is allowed to
//! write anything**, and nothing in this process ever removes it.
//! [`discard_if_unsynced`] removes the whole index directory when it finds one,
//! and is called at boot before the snapshot restore.
//!
//! That is not as expensive as it sounds, because the live index directory was
//! never recoverable state in the first place. A boot restores the newest
//! snapshot over it wholesale, and with no snapshot the writer replays the log
//! from offset zero — see the module docs on `wagon_ingest::writer`. Discarding
//! the directory removes work rather than adding it: the replay was going to
//! re-upsert every one of those documents anyway.
//!
//! Note what the marker is *not*. It is not a crash flag: nothing clears it on
//! a clean shutdown, so every restart of an on-demand index discards and
//! rebuilds, and `Recovered::discarded_unsynced` is non-zero on a boot that
//! went perfectly. That is deliberate. A flag cleared on shutdown would have
//! to be cleared after a commit that fsynced everything written since the last
//! one, including by the merge threads, which are still running at that point
//! and are not something this code can hold still — so the clear would be a
//! promise made on a race. Not making it costs a boot the replay it was going
//! to do anyway, and buys an interlock with one state instead of two.
//!
//! The marker is placed beside the directory and not inside it on purpose. A
//! snapshot copies `index/` wholesale, so a marker inside would travel into the
//! snapshot and then come back out of a restore, and a restored directory
//! *is* trustworthy — it was fsynced before the snapshot was published.
//!
//! # The invariant this rests on
//!
//! **Nothing may be recoverable only from the live index directory.** The two
//! stores of record are the write-ahead log and published snapshots; an index
//! commit makes documents visible and contributes nothing to recovery. A shard
//! that has no log of its own to replay — a follower, which is fed by its
//! primary — breaks that invariant and must therefore keep
//! [`Durability::EveryCommit`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    AntiCallToken, Directory, FileHandle, Lock, MmapDirectory, TerminatingWrite, WatchCallback,
    WatchHandle, WritePtr,
};
use wagon_core::{Result, WagonError};

/// What a commit promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// A commit is visible *and* durable: Tantivy's own behaviour, every file
    /// fsynced and the directory fsynced behind it. The only correct choice
    /// for a shard whose directory is the sole record of its contents.
    #[default]
    EveryCommit,
    /// A commit is visible only. Nothing is fsynced, and the directory carries
    /// a marker saying so; see the module docs for what makes that safe.
    OnDemand,
}

/// How many device flushes this process has skipped because a directory was
/// opened [`Durability::OnDemand`].
///
/// Bumped once per `fdatasync` that Tantivy's own `MmapDirectory` would have
/// issued and this one does not. It exists so a test can tell the difference
/// between "the wrapper is installed" and "the wrapper is installed and is on
/// the path a commit actually takes" — the first is what a marker file proves,
/// and the second is what the throughput depends on. Process-global and never
/// reset, so a test must take a delta.
///
/// Be precise about what it does *not* prove: that an fsync was skipped says
/// nothing about whether the drive would have honoured one.
pub fn syncs_skipped() -> u64 {
    SYNCS_SKIPPED.load(Ordering::Relaxed)
}

static SYNCS_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The marker that says "a process wrote this index directory without
/// fsyncing it, and may have stopped half way".
///
/// A sibling of the directory rather than a file inside it, so that a snapshot
/// — which copies the directory — never carries one.
pub fn unsynced_marker(index_dir: &Path) -> PathBuf {
    let name = index_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "index".to_string());
    index_dir.with_file_name(format!("{name}.unsynced"))
}

/// Remove an index directory a previous process may have left torn.
///
/// Returns whether anything was discarded. Call this at boot, **before**
/// restoring a snapshot over the directory: the restore puts trustworthy files
/// there and this would throw them away.
///
/// Deliberately not "repair" and not "try to open it and see". A Tantivy
/// directory whose `meta.json` survived a power cut and whose segments did not
/// can open perfectly and answer queries with nothing in them, and there is no
/// checksum anywhere that distinguishes that from an index that is genuinely
/// empty. The only honest reading of the marker is that the directory tells
/// you nothing, so nothing in it is kept.
pub fn discard_if_unsynced(index_dir: &Path) -> Result<bool> {
    let marker = unsynced_marker(index_dir);
    if !marker.exists() {
        return Ok(false);
    }
    tracing::warn!(
        dir = %index_dir.display(),
        "the index directory was left unsynced by a previous run; discarding it \
         and rebuilding from the snapshot and the log"
    );
    if index_dir.exists() {
        fs::remove_dir_all(index_dir)?;
    }
    // The directory goes first. A crash between the two leaves the marker
    // behind over an absent directory, which the next boot reads as "discard
    // again" and is a no-op. The other order would leave a torn directory with
    // nothing saying so, which is the state this whole mechanism exists to
    // make impossible.
    fs::remove_file(&marker)?;
    if let Some(parent) = marker.parent() {
        fsync_dir(parent);
    }
    Ok(true)
}

/// Create the marker and get it on the disk, before the caller opens the
/// directory it describes.
fn mark_unsynced(index_dir: &Path) -> Result<()> {
    let marker = unsynced_marker(index_dir);
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    let f = File::create(&marker)?;
    // An unsynced marker warning about unsynced writes would be no warning at
    // all: the power cut that tears the index is the same one that loses the
    // marker.
    f.sync_all()?;
    drop(f);
    if let Some(parent) = marker.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

/// fsync a directory, so an entry created inside it survives. Best-effort:
/// some filesystems refuse `fsync` on a directory handle, and failing the open
/// of an index over that is worse than the risk.
fn fsync_dir(dir: &Path) {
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

/// Open the Tantivy directory for `dir` under this policy.
///
/// Under [`Durability::OnDemand`] the marker is written and fsynced first, so
/// that there is no window in which Tantivy has written to the directory
/// without the disk saying the directory cannot be trusted.
pub(crate) fn open_directory(dir: &Path, durability: Durability) -> Result<Box<dyn Directory>> {
    let open = || {
        MmapDirectory::open(dir)
            .map_err(|e| WagonError::Storage(format!("open {}: {e}", dir.display())))
    };
    match durability {
        // Not wrapped at all, so an index that wants Tantivy's own guarantees
        // gets Tantivy's own code path.
        Durability::EveryCommit => Ok(Box::new(open()?)),
        Durability::OnDemand => {
            mark_unsynced(dir)?;
            Ok(Box::new(UnsyncedDirectory {
                inner: open()?,
                root: dir.to_path_buf(),
            }))
        }
    }
}

/// An `MmapDirectory` with every fsync taken out.
///
/// Three places in Tantivy's write path reach the device, and all three are
/// reachable through this trait: the `TerminatingWrite` that closes a segment
/// file, the temp-file sync inside `atomic_write` (which is how `meta.json`
/// and `.managed.json` are replaced), and `sync_directory`. Skipping all three
/// is what makes a commit cost sealing and nothing else.
#[derive(Clone)]
struct UnsyncedDirectory {
    inner: MmapDirectory,
    root: PathBuf,
}

impl std::fmt::Debug for UnsyncedDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UnsyncedDirectory({})", self.root.display())
    }
}

impl Directory for UnsyncedDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }

    fn delete(&self, path: &Path) -> std::result::Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn exists(&self, path: &Path) -> std::result::Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    fn open_write(&self, path: &Path) -> std::result::Result<WritePtr, OpenWriteError> {
        // `into_inner` rather than another `BufWriter` around the one Tantivy
        // returns: the buffer is empty at this point so it cannot fail, and
        // two layers of buffering on every segment file would be a cost paid
        // for nothing.
        let inner = self.inner.open_write(path)?.into_inner().map_err(|e| {
            OpenWriteError::wrap_io_error(io::Error::other(e.to_string()), path.to_path_buf())
        })?;
        Ok(BufWriter::new(Box::new(UnsyncedWrite(inner))))
    }

    fn atomic_read(&self, path: &Path) -> std::result::Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }

    /// Atomic, still: the rename stays. A half-written `meta.json` would be
    /// unreadable rather than stale, and a reader in this process -- which has
    /// not lost power -- must never see one.
    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        let full = self.root.join(path);
        let parent = full.parent().unwrap_or(&self.root);
        let (mut file, tmp) = tempfile_in(parent)?;
        let written = file.write_all(data).and_then(|()| file.flush());
        drop(file);
        if let Err(e) = written {
            // Tantivy's own `atomic_write` leans on `NamedTempFile`'s drop to
            // do this. Nothing sweeps this directory, so a failed write that
            // left its scratch file behind would accumulate one per attempt.
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // No `sync_data` on the temp file and no `fsync` on the directory
        // after the rename. That is the whole point, and it is why the
        // `.unsynced` marker exists.
        SYNCS_SKIPPED.fetch_add(2, Ordering::Relaxed);
        fs::rename(&tmp, &full)
    }

    fn sync_directory(&self) -> io::Result<()> {
        SYNCS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn watch(&self, watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(watch_callback)
    }

    fn acquire_lock(
        &self,
        lock: &Lock,
    ) -> std::result::Result<tantivy::directory::DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
}

/// A unique file in `dir`, and its path. Not `tempfile`: this crate does not
/// depend on it outside tests, and the requirement here is only that the name
/// is not in use, because the file is renamed over its target immediately.
fn tempfile_in(dir: &Path) -> io::Result<(File, PathBuf)> {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..1024 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".wagon-tmp-{pid}-{n}"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free temporary file name"))
}

/// The segment-file writer with its `fdatasync` removed.
struct UnsyncedWrite(Box<dyn TerminatingWrite + Send + Sync>);

impl Write for UnsyncedWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl TerminatingWrite for UnsyncedWrite {
    fn terminate_ref(&mut self, _: AntiCallToken) -> io::Result<()> {
        // `flush`, not `terminate_ref`: the bytes must reach the kernel, or a
        // reader in this process would not see them. Tantivy's own
        // `terminate_ref` is `flush` followed by `sync_data`, and `sync_data`
        // is the device flush this whole module exists to avoid.
        SYNCS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_sits_beside_the_directory_not_inside_it() {
        // A marker inside `index/` would be copied into every snapshot and
        // come back out of a restore, condemning a directory that had just
        // been proven durable.
        let marker = unsynced_marker(Path::new("/var/lib/wagon/posts/index"));
        assert_eq!(marker, Path::new("/var/lib/wagon/posts/index.unsynced"));
    }

    #[test]
    fn discarding_is_a_no_op_without_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index");
        fs::create_dir_all(&index).unwrap();
        fs::write(index.join("meta.json"), b"{}").unwrap();
        assert!(!discard_if_unsynced(&index).unwrap());
        assert!(
            index.join("meta.json").exists(),
            "a clean directory is kept"
        );
    }

    #[test]
    fn a_marked_directory_is_discarded_whole_and_the_marker_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index");
        fs::create_dir_all(&index).unwrap();
        fs::write(index.join("meta.json"), b"{}").unwrap();
        mark_unsynced(&index).unwrap();

        assert!(discard_if_unsynced(&index).unwrap());
        assert!(!index.exists(), "the directory was kept");
        assert!(
            !unsynced_marker(&index).exists(),
            "the marker outlived the directory, so every later boot would discard again"
        );
        // And a second call has nothing left to do.
        assert!(!discard_if_unsynced(&index).unwrap());
    }

    #[test]
    fn a_marker_with_no_directory_still_clears() {
        // The window inside `discard_if_unsynced` itself: the directory is
        // removed, then the marker. A crash in between must not wedge the
        // next boot.
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index");
        fs::create_dir_all(&index).unwrap();
        mark_unsynced(&index).unwrap();
        fs::remove_dir_all(&index).unwrap();
        assert!(discard_if_unsynced(&index).unwrap());
        assert!(!unsynced_marker(&index).exists());
    }
}
