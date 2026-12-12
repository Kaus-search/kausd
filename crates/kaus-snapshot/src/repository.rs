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
//! Only `fs` exists. `s3` is the obvious next one and is deliberately absent
//! rather than half-present: a backup target that silently does not work is worse
//! than one that is openly missing, because you find out when you need it.

use kaus_core::{KausError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The file in the data directory that holds every registered repository.
pub const REPOSITORIES_FILE: &str = "repositories.json";

/// What kind of place a repository is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "settings")]
pub enum RepositoryKind {
    /// A directory on a filesystem this process can write to. Put it on storage
    /// separate from the data directory, or it protects against nothing.
    Fs { location: PathBuf },
}

/// A registered repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    pub name: String,
    #[serde(flatten)]
    pub kind: RepositoryKind,
    /// How many snapshots to keep here. `None` keeps every one, which is a
    /// choice an operator should make deliberately rather than inherit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain: Option<usize>,
}

impl Repository {
    /// Where this repository keeps the snapshots of one index.
    pub fn index_root(&self, index: &str) -> PathBuf {
        match &self.kind {
            RepositoryKind::Fs { location } => location.join(index),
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
            return Err(KausError::BadRequest(format!(
                "repository name {:?} must be non-empty and only letters, digits, \
                 `-` or `_`",
                self.name
            )));
        }
        match &self.kind {
            RepositoryKind::Fs { location } => {
                if location.as_os_str().is_empty() {
                    return Err(KausError::BadRequest(
                        "fs repository needs a `location`".into(),
                    ));
                }
                if !location.is_absolute() {
                    return Err(KausError::BadRequest(format!(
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
                    return Err(KausError::BadRequest(format!(
                        "repository location {} is inside the data directory {}: a \
                         backup there is lost with whatever loses the data directory",
                        location.display(),
                        data_dir.display()
                    )));
                }
                std::fs::create_dir_all(location).map_err(|e| {
                    KausError::BadRequest(format!(
                        "cannot use {} as a repository: {e}",
                        location.display()
                    ))
                })?;
                // Writable, checked now rather than at the first backup.
                let probe = location.join(".kaus-write-probe");
                std::fs::write(&probe, b"").map_err(|e| {
                    KausError::BadRequest(format!(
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
                .map_err(|e| KausError::Storage(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(KausError::Storage(format!("{}: {e}", path.display()))),
        }
    }

    /// Write the registry, atomically: a crash leaves the old one, never a
    /// truncated file that would lose every registration at once.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join(REPOSITORIES_FILE);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        kaus_ingest::fsutil::fsync_dir(data_dir);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<&Repository> {
        self.repositories
            .get(name)
            .ok_or_else(|| KausError::BadRequest(format!("no such repository: {name}")))
    }
}

#[cfg(test)]
mod tests;
