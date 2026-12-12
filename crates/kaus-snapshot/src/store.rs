//! Where snapshots are kept.
//!
//! The consistency rules — what gets frozen, in what order, under which lock —
//! live in [`crate::LocalSnapshotter`] and are the same wherever the bytes end
//! up. This trait is the narrow seam underneath: *put this finished directory
//! somewhere, atomically; get it back; list what is there; delete one.* A
//! backend has no say in correctness, only in placement.
//!
//! [`LocalDirStore`] is the only implementation today. See [`s3`] for the shape
//! of the object-storage one and why it is not written yet.

use kaus_core::{KausError, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Marker prefix for a snapshot under construction. Never listed, never
/// restored, always safe to delete: a directory with this prefix is by
/// definition one whose `publish` did not complete.
pub const STAGING_PREFIX: &str = ".staging-";

/// The file inside a snapshot that makes it a snapshot. A directory without it
/// is incomplete and is ignored by [`SnapshotStore::list`].
pub const CHECKPOINT_FILE: &str = "CHECKPOINT.json";

/// Placement backend for finished snapshots.
pub trait SnapshotStore: Send + Sync {
    /// Human-readable description of where snapshots go, for logs.
    fn describe(&self) -> String;

    /// A local directory to build snapshot `id` in. It must not be visible to
    /// [`list`](SnapshotStore::list) until [`publish`](SnapshotStore::publish).
    fn staging_dir(&self, id: &str) -> Result<PathBuf>;

    /// Make the staged directory the snapshot `id`, all at once.
    ///
    /// The contract is the hard part, not the signature: a crash at any point
    /// during this call must leave either no snapshot `id` at all, or a complete
    /// one. A partially published snapshot that `list` can see is a corruption
    /// bug, because the next boot would restore from it.
    fn publish(&self, id: &str, staging: &Path) -> Result<()>;

    /// Local path of snapshot `id` if the backend already has it on this
    /// filesystem, letting restore read it in place instead of copying it
    /// twice. Remote backends return `None`.
    fn local_path(&self, _id: &str) -> Option<PathBuf> {
        None
    }

    /// Materialise snapshot `id` into the local directory `into`. Only called
    /// when [`local_path`](SnapshotStore::local_path) returns `None`.
    fn fetch(&self, id: &str, into: &Path) -> Result<()>;

    /// Complete snapshots, oldest first. Ids sort lexicographically in the order
    /// they were taken, so the last entry is the newest.
    fn list(&self) -> Result<Vec<String>>;

    fn delete(&self, id: &str) -> Result<()>;

    /// Remove every staging directory. Returns how many were removed. Safe at
    /// any time: a staging directory is unreachable by definition.
    fn clean_staging(&self) -> Result<usize>;
}

/// Snapshots as directories under a local root.
pub struct LocalDirStore {
    root: PathBuf,
}

impl LocalDirStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(LocalDirStore { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn staging_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{STAGING_PREFIX}{id}"))
    }
}

impl SnapshotStore for LocalDirStore {
    fn describe(&self) -> String {
        format!("local directory {}", self.root.display())
    }

    fn staging_dir(&self, id: &str) -> Result<PathBuf> {
        let path = self.staging_path(id);
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn publish(&self, id: &str, staging: &Path) -> Result<()> {
        let final_path = self.root.join(id);
        if final_path.exists() {
            return Err(KausError::AlreadyExists(format!("snapshot {id}")));
        }
        // Everything inside must be on the disk before the directory entry that
        // makes it reachable, or a crash could leave a named snapshot of empty
        // files — which is worse than no snapshot, because it looks valid.
        kaus_ingest::fsutil::fsync_tree(staging)?;
        fs::rename(staging, &final_path)?;
        kaus_ingest::fsutil::fsync_dir(&self.root);
        Ok(())
    }

    fn local_path(&self, id: &str) -> Option<PathBuf> {
        let p = self.root.join(id);
        p.join(CHECKPOINT_FILE).exists().then_some(p)
    }

    fn fetch(&self, id: &str, into: &Path) -> Result<()> {
        kaus_ingest::fsutil::replace_dir(into, &self.root.join(id))
    }

    fn list(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(STAGING_PREFIX) {
                continue;
            }
            if !entry.path().join(CHECKPOINT_FILE).exists() {
                tracing::warn!(id = %name, "snapshot directory has no checkpoint; ignoring");
                continue;
            }
            ids.push(name);
        }
        ids.sort();
        Ok(ids)
    }

    fn delete(&self, id: &str) -> Result<()> {
        let path = self.root.join(id);
        if path.exists() {
            fs::remove_dir_all(path)?;
            kaus_ingest::fsutil::fsync_dir(&self.root);
        }
        Ok(())
    }

    fn clean_staging(&self) -> Result<usize> {
        let mut removed = 0;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(STAGING_PREFIX) && entry.file_type()?.is_dir() {
                tracing::info!(dir = %name, "removing abandoned snapshot staging directory");
                fs::remove_dir_all(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Historical note: the object-storage backend now exists.
///
/// See [`crate::remote::RemoteSnapshotStore`]. This module is kept only so the
/// reasoning below — why the checkpoint has to be uploaded last — stays next
/// to the trait it constrains.
///
///
/// It is implemented over `object_store`, which covers `s3://` and anything
/// speaking the S3 API, plus `file://` and `memory://`. Those last two are not
/// toys: they are what its tests run against, so the code under test is the
/// real backend and not a fake. A fake would have been actively dangerous
/// here, because SPEC.md says a booting replica restores from object storage,
/// and an implementation that quietly wrote nowhere would look like working
/// disaster recovery right up to the disaster.
///
/// It is a [`SnapshotStore`], nothing more — no consistency logic moves into it:
///
/// ```ignore
/// pub struct S3Store { client: aws_sdk_s3::Client, bucket: String, prefix: String }
///
/// impl SnapshotStore for S3Store {
///     // staging_dir  -> a local scratch directory; the snapshot is still built
///     //                 on local disk, because the three stores' `persist`
///     //                 methods write files.
///     // publish      -> upload every file under `staging` to
///     //                 s3://bucket/prefix/<id>/..., CHECKPOINT.json LAST.
///     //                 S3 has no atomic directory rename, so the checkpoint
///     //                 file is the commit record: `list` already treats a
///     //                 directory without one as incomplete, so an interrupted
///     //                 upload is invisible exactly as it is locally. An
///     //                 abandoned upload is cleaned by a lifecycle rule on the
///     //                 prefix, which is the remote equivalent of
///     //                 `clean_staging`.
///     // local_path   -> None.
///     // fetch        -> download the prefix into `into`.
///     // list         -> ListObjectsV2 with delimiter "/", keep ids whose
///     //                 CHECKPOINT.json exists.
///     // delete       -> DeleteObjects over the prefix.
/// }
/// ```
///
/// One thing to get right that the local backend gets for free: uploads must be
/// ordered so the checkpoint lands last. Everywhere else in this crate the
/// "complete" marker is created atomically by `rename`; on S3 it has to be
/// created by sequencing.
pub mod s3 {}
