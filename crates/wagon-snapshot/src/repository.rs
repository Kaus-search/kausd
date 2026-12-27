//! Named snapshot repositories, in the shape OpenSearch uses.
//!
//! A repository is a place snapshots go, registered once and referred to by name
//! afterwards. OpenSearch's model, and the reason to copy it rather than invent
//! one: an operator who has run OpenSearch already knows what `PUT /_snapshot/backups`
//! means, and the runbook they wrote for it mostly still applies.
//!
//! The thing a repository is *not* is a second copy of the durability story. An
//! index always snapshots into its own directory under the data dir -- that is
//! what boot restores from, and it is not optional. A repository is where copies
//! go *as well*, for backup off the machine. Conflating the two would mean a
//! misconfigured repository could cost you the ability to restart, which is a
//! much worse failure than a missed backup.
//!
//! Two kinds: `fs`, a directory this process can write to, and `s3`, a bucket.
//! Both are reached the same way, through [`Repository::store_for`], which
//! hands back a [`SnapshotStore`]. Nothing above this module knows which kind
//! it is holding -- that is what makes the two interchangeable, and it is why
//! the routes no longer touch the filesystem themselves.
//!
//! An `s3` repository takes its credentials, region and endpoint from the
//! process environment, never from the registry. The registry is a plain file
//! in the data directory, and `GET /v1/_snapshot` returns what is in it.

use crate::remote::RemoteSnapshotStore;
use crate::store::{LocalDirStore, SnapshotStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use wagon_core::{Result, WagonError};

/// The file in the data directory that holds every registered repository.
pub const REPOSITORIES_FILE: &str = "repositories.json";

/// What kind of place a repository is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "settings")]
pub enum RepositoryKind {
    /// A directory on a filesystem this process can write to. Put it on storage
    /// separate from the data directory, or it protects against nothing.
    Fs { location: PathBuf },
    /// A bucket, reached over the S3 API. Credentials, region and a custom
    /// endpoint come from the environment the way every other AWS tool reads
    /// them, so they are never written into the repository registry -- which
    /// is a plain file in the data directory that `GET /v1/_snapshot` hands
    /// back to anyone who asks.
    S3 {
        bucket: String,
        /// Prefix inside the bucket. Without one the repository is the whole
        /// bucket, which is allowed but rarely meant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_path: Option<String>,
    },
}

/// A registered repository.
///
/// # Why there is no `retain` here
///
/// There used to be one, written into the registry and read by nothing. It is
/// gone rather than implemented, and `PUT /v1/_snapshot/{repo}` now says so
/// instead of accepting it. The reason is that "keep the newest N" is not a
/// question this type can answer:
///
/// - A backup's name is written by whoever took it, not generated. The store
///   lists names in lexicographic order, which is age order for the ids the
///   snapshotter mints and nothing at all for `before-upgrade`,
///   `nightly-2026-12-01` and `pre-migration`. Counting down that list deletes
///   whatever sorts first, which is not the oldest.
/// - Ordering by timestamp instead fixes that and breaks the other half. A
///   backup is only whole if every shard's copy of it survives, and each node
///   prunes its own shard directories with no coordination. Two nodes that
///   disagree by one about which backup is oldest leave a backup that lists as
///   present and restores with a gap — a backup that is wrong only when you
///   need it.
///
/// So retention over a repository is either unsafe or needs agreement the
/// engine does not have. What does prune is `--snapshot-retain`, over the
/// *local* snapshots, where the ids are generated and one node owns them.
/// For a repository, a bucket lifecycle rule or `DELETE
/// /v1/_snapshot/{repo}/{name}` is the answer, and both already work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    pub name: String,
    #[serde(flatten)]
    pub kind: RepositoryKind,
}

impl Repository {
    /// Where this repository keeps the snapshots of one index, when that is a
    /// path at all. `None` for a repository that is not on a filesystem.
    pub fn index_root(&self, index: &str) -> Option<PathBuf> {
        match &self.kind {
            RepositoryKind::Fs { location } => Some(location.join(index)),
            RepositoryKind::S3 { .. } => None,
        }
    }

    /// The URL of this repository, or of one index inside it.
    ///
    /// Only meaningful for a remote kind; `Fs` is addressed by path.
    fn url_for(&self, index: Option<&str>) -> Option<String> {
        match &self.kind {
            RepositoryKind::Fs { .. } => None,
            RepositoryKind::S3 { bucket, base_path } => {
                let mut url = format!("s3://{bucket}");
                if let Some(base) = base_path {
                    let base = base.trim_matches('/');
                    if !base.is_empty() {
                        url.push('/');
                        url.push_str(base);
                    }
                }
                if let Some(index) = index {
                    url.push('/');
                    url.push_str(index);
                }
                Some(url)
            }
        }
    }

    /// A store for one index's snapshots in this repository.
    ///
    /// `scratch` is where a remote backend stages a snapshot before uploading
    /// it; a filesystem repository ignores it, because it stages in place.
    pub fn store_for(&self, index: &str, scratch: &Path) -> Result<Box<dyn SnapshotStore>> {
        match &self.kind {
            RepositoryKind::Fs { location } => {
                Ok(Box::new(LocalDirStore::new(location.join(index))?))
            }
            RepositoryKind::S3 { .. } => {
                let url = self
                    .url_for(Some(index))
                    .expect("S3 repository always has a url");
                let store = RemoteSnapshotStore::open(&url, scratch.join(index))?;
                Ok(Box::new(store))
            }
        }
    }

    /// The indices that have snapshots in this repository.
    ///
    /// Read from the repository itself rather than from the live server, so a
    /// backup of an index that has since been deleted can still be listed and
    /// removed -- which is most of the reason it was backed up.
    pub fn indices(&self, scratch: &Path) -> Result<Vec<String>> {
        match &self.kind {
            RepositoryKind::Fs { location } => {
                if !location.is_dir() {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                for entry in std::fs::read_dir(location)?.flatten() {
                    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') {
                        continue;
                    }
                    out.push(name);
                }
                out.sort();
                Ok(out)
            }
            RepositoryKind::S3 { .. } => {
                let url = self.url_for(None).expect("S3 repository always has a url");
                RemoteSnapshotStore::open(&url, scratch)?.child_prefixes()
            }
        }
    }

    /// Reject a repository that cannot work, before it is registered rather than
    /// when a backup is first attempted.
    pub fn check(&self, data_dir: &Path) -> Result<()> {
        if self.name.is_empty()
            || !self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(WagonError::BadRequest(format!(
                "repository name {:?} must be non-empty and only letters, digits, \
                 `-` or `_`",
                self.name
            )));
        }
        match &self.kind {
            RepositoryKind::S3 { bucket, base_path } => {
                if bucket.trim().is_empty() {
                    return Err(WagonError::BadRequest(
                        "s3 repository needs a `bucket`".into(),
                    ));
                }
                // A bucket name is not a URL and not a path. Catching this
                // here turns a confusing failure at the first backup into a
                // clear one at registration.
                if bucket.contains("://") || bucket.contains('/') {
                    return Err(WagonError::BadRequest(format!(
                        "bucket {bucket:?} should be the name alone; put any prefix in `base_path`"
                    )));
                }
                if let Some(base) = base_path {
                    if base.starts_with('/') {
                        return Err(WagonError::BadRequest(format!(
                            "base_path {base:?} must not start with /: it is a prefix inside the bucket, not a path"
                        )));
                    }
                }
                Ok(())
            }
            RepositoryKind::Fs { location } => {
                if location.as_os_str().is_empty() {
                    return Err(WagonError::BadRequest(
                        "fs repository needs a `location`".into(),
                    ));
                }
                if !location.is_absolute() {
                    return Err(WagonError::BadRequest(format!(
                        "repository location {} must be absolute: a relative path \
                         depends on the working directory the server happened to \
                         start in",
                        location.display()
                    )));
                }
                // Inside the data directory it would be deleted with the thing it
                // is meant to protect, and would be snapshotted into itself.
                //
                // Both sides are resolved first. On macOS a temporary directory is
                // reached through a symlink (`/var` -> `/private/var`), so comparing
                // one resolved path against one unresolved path finds no containment
                // where there plainly is some -- which is how this check first
                // failed to fire.
                let data = resolve(data_dir);
                let loc = resolve(location);
                if loc.starts_with(&data) {
                    return Err(WagonError::BadRequest(format!(
                        "repository location {} is inside the data directory {}: a \
                         backup there is lost with whatever loses the data directory",
                        location.display(),
                        data_dir.display()
                    )));
                }
                std::fs::create_dir_all(location).map_err(|e| {
                    WagonError::BadRequest(format!(
                        "cannot use {} as a repository: {e}",
                        location.display()
                    ))
                })?;
                // Writable, checked now rather than at the first backup.
                let probe = location.join(".wagon-write-probe");
                std::fs::write(&probe, b"").map_err(|e| {
                    WagonError::BadRequest(format!(
                        "repository {} is not writable: {e}",
                        location.display()
                    ))
                })?;
                let _ = std::fs::remove_file(&probe);
                Ok(())
            }
        }
    }
}

/// Resolve a path as far as it exists, keeping the part that does not yet.
///
/// `canonicalize` fails outright on a path whose last components have not been
/// created, which is the normal case for a repository being registered for the
/// first time. This resolves the longest existing prefix -- following symlinks,
/// which is the whole point -- and rejoins the remainder.
fn resolve(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(real) = cur.canonicalize() {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Every registered repository, persisted so they survive a restart.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Repositories {
    #[serde(default)]
    pub repositories: BTreeMap<String, Repository>,
}

impl Repositories {
    /// Read the registry, or an empty one if nothing has been registered.
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(REPOSITORIES_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| WagonError::Storage(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(WagonError::Storage(format!("{}: {e}", path.display()))),
        }
    }

    /// Write the registry, atomically: a crash leaves the old one, never a
    /// truncated file that would lose every registration at once.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join(REPOSITORIES_FILE);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        wagon_ingest::fsutil::fsync_dir(data_dir);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<&Repository> {
        self.repositories
            .get(name)
            .ok_or_else(|| WagonError::BadRequest(format!("no such repository: {name}")))
    }
}

#[cfg(test)]
mod tests;
