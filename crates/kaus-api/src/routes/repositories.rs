//! Snapshot repositories, in the shape OpenSearch uses.
//!
//! `PUT /v1/_snapshot/{repo}` registers one, `PUT /v1/_snapshot/{repo}/{name}`
//! puts a backup in it, `GET` lists and `DELETE` removes. An operator who has run
//! OpenSearch already knows these; copying the shape is most of the value.
//!
//! What is deliberately *not* copied is OpenSearch's restore endpoint. Restoring
//! replaces the files an index is serving from, which here happens while nothing
//! is reading them -- at boot, before the index is live. An online `_restore`
//! would have to quiesce the index, swap its files and reopen it, and getting
//! that wrong costs data rather than uptime. Restoring is therefore a deliberate,
//! offline act: copy the backup into the index's snapshot directory and start the
//! server, which restores the newest snapshot it finds. `kausctl restore` does
//! exactly that and refuses to run against a directory a server is using.

use axum::extract::{Path as AxPath, State};
use axum::Json;
use kaus_core::KausError;
use kaus_snapshot::repository::{Repositories, Repository, RepositoryKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{blocking, AppState};
use crate::error::ApiResult;

#[derive(Debug, Serialize)]
pub struct Acknowledged {
    pub acknowledged: bool,
}

#[derive(Debug, Serialize)]
pub struct BackupResponse {
    pub snapshot: String,
    pub repository: String,
    pub indices: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct SnapshotList {
    pub snapshots: Vec<SnapshotEntry>,
}

#[derive(Debug, Serialize)]
pub struct SnapshotEntry {
    pub snapshot: String,
    pub indices: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct RepositoryBody {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub settings: Value,
    #[serde(default)]
    pub retain: Option<usize>,
}

fn data_dir(state: &AppState) -> Result<std::path::PathBuf, KausError> {
    state
        .engine
        .data_dir()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| KausError::BadRequest("this engine has no data directory".into()))
}

/// Reject anything that would escape the repository root when used as a path
/// segment. Names arrive from a URL, so this is the boundary that matters.
fn check_name(what: &str, name: &str) -> Result<(), KausError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || name.starts_with('.')
    {
        return Err(KausError::BadRequest(format!(
            "{what} name {name:?} must be non-empty, must not start with `.`, and may \
             only contain letters, digits, `-`, `_` or `.`"
        )));
    }
    Ok(())
}

/// `PUT /v1/_snapshot/{repo}` — register a repository.
pub async fn put(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
    Json(body): Json<RepositoryBody>,
) -> ApiResult<Json<Acknowledged>> {
    check_name("repository", &repo)?;
    let kind = match body.kind.as_str() {
        "fs" => {
            let location = body
                .settings
                .get("location")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    KausError::BadRequest("fs repository needs `settings.location`".into())
                })?;
            RepositoryKind::Fs {
                location: location.into(),
            }
        }
        other => {
            return Err(KausError::BadRequest(format!(
                "unknown repository type {other:?}. Only `fs` exists; `s3` is absent \
                 rather than half-working, because a backup target that silently does \
                 not work is worse than one that is openly missing"
            ))
            .into())
        }
    };
    let dir = data_dir(&state)?;
    let repository = Repository {
        name: repo.clone(),
        kind,
        retain: body.retain,
    };
    let out = blocking(move || {
        // Checked before it is written, so a repository in the registry is one
        // that worked at least once.
        repository.check(&dir)?;
        let mut regs = Repositories::load(&dir)?;
        regs.repositories.insert(repo.clone(), repository);
        regs.save(&dir)?;
        Ok(Acknowledged { acknowledged: true })
    })
    .await?;
    Ok(Json(out))
}

/// `GET /v1/_snapshot` — every registered repository.
pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Repositories>> {
    let dir = data_dir(&state)?;
    let regs = blocking(move || Repositories::load(&dir)).await?;
    Ok(Json(regs))
}

/// `GET /v1/_snapshot/{repo}` — one repository.
pub async fn get(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
) -> ApiResult<Json<Repository>> {
    let dir = data_dir(&state)?;
    let found = blocking(move || Repositories::load(&dir)?.get(&repo).cloned()).await?;
    Ok(Json(found))
}

/// `DELETE /v1/_snapshot/{repo}` — forget a repository.
///
/// Forgets it; the backups in it are left alone. Deleting someone's backups
/// because they unregistered the place those backups live is not a thing an
/// operator would thank you for.
pub async fn delete(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
) -> ApiResult<Json<Acknowledged>> {
    let dir = data_dir(&state)?;
    let out = blocking(move || {
        let mut regs = Repositories::load(&dir)?;
        if regs.repositories.remove(&repo).is_none() {
            return Err(KausError::BadRequest(format!("no such repository: {repo}")));
        }
        regs.save(&dir)?;
        Ok(Acknowledged { acknowledged: true })
    })
    .await?;
    Ok(Json(out))
}

/// `PUT /v1/_snapshot/{repo}/{name}` — back every index up into a repository.
pub async fn backup(
    State(state): State<AppState>,
    AxPath((repo, name)): AxPath<(String, String)>,
) -> ApiResult<Json<BackupResponse>> {
    check_name("snapshot", &name)?;
    let dir = data_dir(&state)?;
    let engine = state.engine.clone();
    let (repo2, name2) = (repo.clone(), name.clone());
    let indices = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo2)?;
        let root = match &repository.kind {
            RepositoryKind::Fs { location } => location.clone(),
        };
        engine.backup_to(&root, &name2)
    })
    .await?;
    Ok(Json(BackupResponse {
        snapshot: name,
        repository: repo,
        indices,
    }))
}

/// `GET /v1/_snapshot/{repo}/_all` — what is in a repository.
pub async fn list_backups(
    State(state): State<AppState>,
    AxPath((repo, _which)): AxPath<(String, String)>,
) -> ApiResult<Json<SnapshotList>> {
    let dir = data_dir(&state)?;
    let out = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo)?;
        let root = match &repository.kind {
            RepositoryKind::Fs { location } => location.clone(),
        };
        // A repository holds `<index>/<snapshot>`, so one snapshot name usually
        // appears under several indices. They are reported as one entry, which is
        // how they were taken.
        let mut by_name: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        if root.is_dir() {
            for index in std::fs::read_dir(&root)?.flatten() {
                if !index.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let index_name = index.file_name().to_string_lossy().to_string();
                for snap in std::fs::read_dir(index.path())?.flatten() {
                    let snap_name = snap.file_name().to_string_lossy().to_string();
                    // Staging directories are not backups.
                    if snap_name.starts_with('.') {
                        continue;
                    }
                    by_name
                        .entry(snap_name)
                        .or_default()
                        .push(index_name.clone());
                }
            }
        }
        Ok(SnapshotList {
            snapshots: by_name
                .into_iter()
                .map(|(snapshot, indices)| SnapshotEntry { snapshot, indices })
                .collect(),
        })
    })
    .await?;
    Ok(Json(out))
}

/// `DELETE /v1/_snapshot/{repo}/{name}` — remove a backup from a repository.
pub async fn delete_backup(
    State(state): State<AppState>,
    AxPath((repo, name)): AxPath<(String, String)>,
) -> ApiResult<Json<Acknowledged>> {
    check_name("snapshot", &name)?;
    let dir = data_dir(&state)?;
    let out = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo)?;
        let root = match &repository.kind {
            RepositoryKind::Fs { location } => location.clone(),
        };
        let mut removed = 0usize;
        if root.is_dir() {
            for index in std::fs::read_dir(&root)?.flatten() {
                let path = index.path().join(&name);
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                    removed += 1;
                }
            }
        }
        if removed == 0 {
            return Err(KausError::BadRequest(format!(
                "no backup {name} in repository {repo}"
            )));
        }
        Ok(Acknowledged { acknowledged: true })
    })
    .await?;
    Ok(Json(out))
}
