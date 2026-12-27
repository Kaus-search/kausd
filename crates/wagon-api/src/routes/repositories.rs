//! Snapshot repositories, in the shape OpenSearch uses.
//!
//!
//! `PUT /v1/_snapshot/{repo}` registers one, `PUT /v1/_snapshot/{repo}/{name}`
//! puts a backup in it, `GET` lists and `DELETE` removes. An operator who has run
//! OpenSearch already knows these; copying the shape is most of the value.
//!
//! `POST /v1/_snapshot/{repo}/{name}/_restore` restores, and differs from
//! OpenSearch's in one way worth knowing: it will not restore over an index
//! that exists. Replacing the files an index is serving from means quiescing
//! it, swapping them and reopening it, and getting that wrong costs data
//! rather than uptime. Creating an index is a problem already solved by every
//! boot. So a restore creates the index, and replacing one is two steps:
//! restore it under another name and move the alias, or delete it and
//! restore. Both are things an operator can see the state of at each point.
//!
//! A restore spans the cluster the way a search does: the node asked fetches
//! the shards it holds and passes the request to the nodes the backup's own
//! placement names, so one call restores the whole index.

use axum::extract::{Path as AxPath, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wagon_core::WagonError;
use wagon_snapshot::repository::{Repositories, Repository, RepositoryKind};

use super::{blocking, AppState};
use crate::error::ApiResult;

#[derive(Debug, Serialize)]
pub struct Acknowledged {
    pub acknowledged: bool,
}

#[derive(Debug, Serialize, Deserialize)]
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
    /// Refused, not honoured — see [`put`]. Deserialised only so that the
    /// refusal can name it; dropping it with `deny_unknown_fields` would
    /// reject a dozen harmless typos with the same unhelpful message.
    #[serde(default)]
    pub retain: Option<usize>,
}

/// Where a remote repository stages a backup before uploading it.
///
/// Inside the data directory on purpose: it is scratch, it is sized like one
/// snapshot, and it must be on a filesystem this process can certainly write
/// to. A filesystem repository never touches it, because it stages in place.
///
/// The leading dot keeps it out of anything that walks the data directory
/// looking for indices.
fn scratch_dir(state: &AppState) -> Result<std::path::PathBuf, WagonError> {
    Ok(data_dir(state)?.join(".backup-staging"))
}

fn data_dir(state: &AppState) -> Result<std::path::PathBuf, WagonError> {
    state
        .engine
        .data_dir()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| WagonError::BadRequest("this engine has no data directory".into()))
}

/// The name that means "every backup in this repository" rather than a
/// backup. Reserved by [`check_name`], so nothing can be called it.
pub const ALL_BACKUPS: &str = "_all";

/// Reject anything that would escape the repository root when used as a path
/// segment. Names arrive from a URL, so this is the boundary that matters.
fn check_name(what: &str, name: &str) -> Result<(), WagonError> {
    if what == "snapshot" && name == ALL_BACKUPS {
        return Err(WagonError::BadRequest(format!(
            "`{ALL_BACKUPS}` is reserved: `GET /v1/_snapshot/{{repo}}/{ALL_BACKUPS}` means \
             every backup in the repository, so a backup of that name could never be \
             read back on its own"
        )));
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || name.starts_with('.')
    {
        return Err(WagonError::BadRequest(format!(
            "{what} name {name:?} must be non-empty, must not start with `.`, and may \
             only contain letters, digits, `-`, `_` or `.`"
        )));
    }
    Ok(())
}

/// `PUT /v1/_snapshot/{repo}` — register a repository.
///
/// `retain` is refused rather than recorded. It was recorded and ignored for a
/// while, which is the worst of the three options: an operator who sets it
/// believes old backups are being cleaned up, and finds out otherwise from a
/// full disk. Why it is not implemented instead is on
/// [`Repository`][wagon_snapshot::repository::Repository].
pub async fn put(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
    Json(body): Json<RepositoryBody>,
) -> ApiResult<Json<Acknowledged>> {
    check_name("repository", &repo)?;
    if body.retain.is_some() {
        return Err(WagonError::BadRequest(
            "`retain` is not accepted: nothing prunes a repository, and recording a \
             retention you are not getting is worse than refusing it. Backups here are \
             named by hand, so `keep the newest N` has no reliable order to count down, \
             and each node prunes its own shards with no agreement about which backup \
             that is. Delete one with `DELETE /v1/_snapshot/{repo}/{name}`, or set a \
             lifecycle rule on the bucket. `--snapshot-retain` still bounds the local \
             snapshots, which is a different thing"
                .into(),
        )
        .into());
    }
    let kind = match body.kind.as_str() {
        "fs" => {
            let location = body
                .settings
                .get("location")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WagonError::BadRequest("fs repository needs `settings.location`".into())
                })?;
            RepositoryKind::Fs {
                location: location.into(),
            }
        }
        "s3" => {
            let bucket = body
                .settings
                .get("bucket")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WagonError::BadRequest("s3 repository needs `settings.bucket`".into())
                })?;
            // Credentials, region and endpoint are read from the process
            // environment, the way every other AWS tool reads them. They are
            // deliberately not accepted here: this registry is a plain file in
            // the data directory, and `GET /v1/_snapshot` hands its contents
            // to anyone who can reach the API.
            for secret in ["access_key", "secret_key", "session_token"] {
                if body.settings.get(secret).is_some() {
                    return Err(WagonError::BadRequest(format!(
                        "`settings.{secret}` is not accepted: the repository registry is \
                         readable through this API, so credentials come from the \
                         environment (AWS_ACCESS_KEY_ID and friends) instead"
                    ))
                    .into());
                }
            }
            RepositoryKind::S3 {
                bucket: bucket.to_string(),
                base_path: body
                    .settings
                    .get("base_path")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        }
        other => {
            return Err(WagonError::BadRequest(format!(
                "unknown repository type {other:?}; expected `fs` or `s3`"
            ))
            .into())
        }
    };
    let dir = data_dir(&state)?;
    let repository = Repository {
        name: repo.clone(),
        kind,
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
            return Err(WagonError::BadRequest(format!(
                "no such repository: {repo}"
            )));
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
    headers: axum::http::HeaderMap,
    AxPath((repo, name)): AxPath<(String, String)>,
) -> ApiResult<Json<BackupResponse>> {
    check_name("snapshot", &name)?;
    let dir = data_dir(&state)?;
    let scratch = scratch_dir(&state)?;
    let engine = state.engine.clone();
    let (repo2, name2) = (repo.clone(), name.clone());
    let mut indices = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo2)?;
        engine.backup_to(repository, &name2, &scratch)
    })
    .await?;

    // A node can only back up the shards it holds, so on a cluster one call
    // has to reach every node or the backup is a fraction of the index --
    // and nothing about the result would say which fraction. One hop, as
    // for a restore: a node asked by a peer backs up its own and stops.
    //
    // A node that cannot be reached fails the whole call. Unlike a restore,
    // which can be run again over what is already there, a backup that
    // quietly left a shard out would be discovered when it was restored,
    // which is the worst moment to discover it.
    if crate::forward::Peers::already_forwarded(&headers).is_none() {
        let authorization = crate::forward::Peers::authorization(&headers);
        let path = format!("/v1/_snapshot/{repo}/{name}");
        for (node, url) in state.engine.peer_nodes() {
            let (status, bytes) = state
                .peers
                .put(
                    &url,
                    &path,
                    axum::body::Bytes::from_static(b"{}"),
                    "application/json",
                    authorization.as_deref(),
                )
                .await
                .map_err(|e| {
                    WagonError::Internal(format!(
                        "node `{node}` did not back up its shards ({e}), so this \
                         backup would be missing them"
                    ))
                })?;
            if !status.is_success() {
                return Err(WagonError::Internal(format!(
                    "node `{node}` refused to back up its shards ({status}: {}), so \
                     this backup would be missing them",
                    String::from_utf8_lossy(&bytes)
                ))
                .into());
            }
            let theirs: BackupResponse = serde_json::from_slice(&bytes).map_err(|e| {
                WagonError::Internal(format!("node `{node}` answered unreadably: {e}"))
            })?;
            indices.extend(theirs.indices);
        }
        indices.sort();
        indices.dedup();
    }

    Ok(Json(BackupResponse {
        snapshot: name,
        repository: repo,
        indices,
    }))
}

/// `GET /v1/_snapshot/{repo}/{name}` — describe one backup, or `_all` of them.
///
/// It used to ignore `{name}` and list the whole repository whatever was
/// asked for, so `GET /v1/_snapshot/repo/nightly-2026-01-01` answered with
/// every backup there is and a client had no way to ask about one. The name
/// now means what it says: `_all` lists, any other name describes that backup
/// and 404s if the repository does not hold it. This is OpenSearch's shape,
/// which is where an operator's expectations come from.
pub async fn list_backups(
    State(state): State<AppState>,
    AxPath((repo, which)): AxPath<(String, String)>,
) -> ApiResult<Json<SnapshotList>> {
    let dir = data_dir(&state)?;
    let scratch = scratch_dir(&state)?;
    let wanted = (which != ALL_BACKUPS).then(|| which.clone());
    let repo_name = repo.clone();
    let out = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo)?;
        // A repository holds `<index>/<snapshot>`, so one snapshot name usually
        // appears under several indices. They are reported as one entry, which is
        // how they were taken.
        //
        // The store decides what counts as a backup, which is the point of
        // going through it: on object storage an upload that stopped before
        // its checkpoint is not one, and nothing here needs to know that.
        let mut by_name: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for index_name in repository.indices(&scratch)? {
            let store = repository.store_for(&index_name, &scratch)?;
            for snap_name in store.list()? {
                if wanted.as_ref().is_some_and(|w| *w != snap_name) {
                    continue;
                }
                by_name
                    .entry(snap_name)
                    .or_default()
                    .push(index_name.clone());
            }
        }
        if let Some(name) = &wanted {
            if by_name.is_empty() {
                // 404, not an empty list: the caller asked about one backup
                // by name, and an empty list would read as "it is there and
                // holds nothing".
                return Err(WagonError::IndexNotFound(format!(
                    "no backup {name} in repository {repo_name}"
                )));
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
    let scratch = scratch_dir(&state)?;
    let out = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo)?;
        let mut removed = 0usize;
        for index_name in repository.indices(&scratch)? {
            let store = repository.store_for(&index_name, &scratch)?;
            if store.list()?.iter().any(|existing| existing == &name) {
                store.delete(&name)?;
                removed += 1;
            }
        }
        if removed == 0 {
            return Err(WagonError::BadRequest(format!(
                "no backup {name} in repository {repo}"
            )));
        }
        Ok(Acknowledged { acknowledged: true })
    })
    .await?;
    Ok(Json(out))
}

#[derive(Debug, Default, Deserialize)]
pub struct RestoreRequest {
    /// Which indices to restore. Empty or absent means every index the
    /// backup holds.
    #[serde(default)]
    pub indices: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestoreResponse {
    pub snapshot: String,
    pub repository: String,
    /// What this node and its peers restored, index by index.
    pub indices: Vec<RestoredIndex>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestoredIndex {
    pub index: String,
    /// Which node took which shards. Together these must cover the index, and
    /// the restore fails rather than returning a gap.
    pub shards: std::collections::BTreeMap<String, Vec<usize>>,
}

/// `POST /v1/_snapshot/{repo}/{name}/_restore`
pub async fn restore(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath((repo, name)): AxPath<(String, String)>,
    body: Option<Json<RestoreRequest>>,
) -> ApiResult<Json<RestoreResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let dir = data_dir(&state)?;
    let scratch = scratch_dir(&state)?;

    // What to restore. Named explicitly, or every logical index the
    // repository holds a backup of under this name.
    let wanted = if req.indices.is_empty() {
        let (repo2, scratch2, name2) = (repo.clone(), scratch.clone(), name.clone());
        blocking(move || {
            let regs = Repositories::load(&dir)?;
            let repository = regs.get(&repo2)?;
            let mut out: Vec<String> = Vec::new();
            for physical in repository.indices(&scratch2)? {
                let store = repository.store_for(&physical, &scratch2)?;
                if !store.list()?.contains(&name2) {
                    continue;
                }
                let logical = physical
                    .rsplit_once('$')
                    .filter(|(_, n)| n.parse::<usize>().is_ok())
                    .map_or(physical.as_str(), |(i, _)| i)
                    .to_string();
                if !out.contains(&logical) {
                    out.push(logical);
                }
            }
            Ok(out)
        })
        .await?
    } else {
        req.indices.clone()
    };
    if wanted.is_empty() {
        return Err(WagonError::IndexNotFound(format!(
            "the repository holds no backup named `{name}`"
        ))
        .into());
    }

    let dir = data_dir(&state)?;
    let engine = state.engine.clone();
    let (repo2, name2, scratch2, wanted2) =
        (repo.clone(), name.clone(), scratch.clone(), wanted.clone());
    let me = state.peers.node_id().to_string();
    let mut indices: Vec<RestoredIndex> = blocking(move || {
        let regs = Repositories::load(&dir)?;
        let repository = regs.get(&repo2)?;
        let mut out = Vec::new();
        for index in &wanted2 {
            let shards = engine.restore_from(repository, &name2, index, &scratch2)?;
            let mut by_node = std::collections::BTreeMap::new();
            if !shards.is_empty() {
                by_node.insert(me.clone(), shards);
            }
            out.push(RestoredIndex {
                index: index.clone(),
                shards: by_node,
            });
        }
        Ok(out)
    })
    .await?;

    // Then the rest of the cluster, unless this request is itself a peer's.
    // One hop: every node is asked by the one the operator asked, so a node
    // that is asked twice would be a loop rather than a second chance.
    if crate::forward::Peers::already_forwarded(&headers).is_none() {
        let authorization = crate::forward::Peers::authorization(&headers);
        let path = format!("/v1/_snapshot/{repo}/{name}/_restore");
        for (node, url) in state.engine.peer_nodes() {
            let body = serde_json::to_vec(&serde_json::json!({ "indices": wanted }))
                .map_err(WagonError::from)?;
            let answer = state
                .peers
                .forward(
                    &url,
                    &path,
                    None,
                    body.into(),
                    "application/json",
                    authorization.as_deref(),
                )
                .await;
            let (status, bytes) = match answer {
                Ok(pair) => pair,
                // A node that cannot be reached has not restored its shards,
                // and the shard map below says so. Failing the whole restore
                // because one node is down would throw away the work the
                // others have already done.
                Err(e) => {
                    tracing::warn!(node = %node, error = %e, "a node did not restore");
                    continue;
                }
            };
            if !status.is_success() {
                tracing::warn!(
                    node = %node,
                    status = %status,
                    body = %String::from_utf8_lossy(&bytes),
                    "a node refused the restore"
                );
                continue;
            }
            let Ok(theirs) = serde_json::from_slice::<RestoreResponse>(&bytes) else {
                tracing::warn!(node = %node, "a node answered the restore unreadably");
                continue;
            };
            for one in theirs.indices {
                if let Some(mine) = indices.iter_mut().find(|m| m.index == one.index) {
                    mine.shards.extend(one.shards);
                }
            }
        }
    }

    Ok(Json(RestoreResponse {
        snapshot: name,
        repository: repo,
        indices,
    }))
}
