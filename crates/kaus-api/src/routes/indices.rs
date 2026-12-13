//! Index lifecycle: `PUT`, `GET` and `DELETE /v1/indices/{index}`.

use super::{blocking, parse_json, AppState};
use crate::engine::{Created, IndexInfo};
use crate::error::ApiResult;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kaus_core::IndexSchema;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct IndexList {
    pub indices: Vec<String>,
}

/// Not in SPEC.md's list, but `kausctl index list` needs it and it costs one
/// line.
pub async fn list(State(state): State<AppState>) -> ApiResult<Json<IndexList>> {
    let engine = state.engine.clone();
    let indices = blocking(move || engine.list_indices()).await?;
    Ok(Json(IndexList { indices }))
}

#[derive(Debug, Serialize)]
pub struct Acknowledged {
    pub acknowledged: bool,
    pub index: String,
    pub created: bool,
}

/// Create an index from a schema. The body is an `IndexSchema`; `name` may be
/// omitted and is then taken from the path. Re-sending the identical schema is
/// a no-op (200); a different one is a 409.
pub async fn create(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut raw: serde_json::Value = parse_json(&body)?;
    if let Some(obj) = raw.as_object_mut() {
        match obj.get("name") {
            None => {
                obj.insert("name".into(), serde_json::Value::String(index.clone()));
            }
            Some(serde_json::Value::String(n)) if *n == index => {}
            Some(other) => {
                return Err(crate::error::ApiError::bad_request(format!(
                    "schema name {other} does not match path {index:?}"
                )))
            }
        }
    }
    let schema: IndexSchema = serde_json::from_value(raw)
        .map_err(|e| crate::error::ApiError::bad_request(format!("schema: {e}")))?;

    // Every node the placement names, not just this one.
    //
    // Creating an index is not an event on the write log -- the schema is a
    // file each node reads at boot -- so there is nothing that carries it
    // across on its own. A schema that existed on one node alone left the
    // others rejecting the writes replicated to them and unable to answer a
    // scattered search, and nothing said so until a write failed. The nodes
    // are right there in the schema being created, so this asks them.
    //
    // Sent before the local create rather than after: a node that refuses
    // the schema should leave the cluster as it was, and the node the
    // operator is talking to is the one it can most easily undo by hand.
    let peers: Vec<(String, String)> =
        if crate::forward::Peers::already_forwarded(&headers).is_some() {
            // A peer's copy of this request. It creates its own and stops, or
            // the three nodes of a cluster would send six requests.
            Vec::new()
        } else {
            let named = schema.nodes();
            state
                .engine
                .peer_nodes()
                .into_iter()
                .filter(|(node, _)| named.iter().any(|n| *n == node))
                .collect()
        };
    if !peers.is_empty() {
        let authorization = crate::forward::Peers::authorization(&headers);
        let path = format!("/v1/indices/{index}");
        let body = serde_json::to_vec(&schema).map_err(kaus_core::KausError::from)?;
        for (node, url) in peers {
            let (status, bytes) = state
                .peers
                .put(
                    &url,
                    &path,
                    body.clone().into(),
                    "application/json",
                    authorization.as_deref(),
                )
                .await
                .map_err(|e| {
                    kaus_core::KausError::Internal(format!(
                        "node `{node}` holds shards of this index and could not be \
                         reached ({e}), so it would not know the schema. Nothing was \
                         created."
                    ))
                })?;
            if !status.is_success() {
                return Err(kaus_core::KausError::Internal(format!(
                    "node `{node}` refused this schema ({status}: {}). Nothing was \
                     created here.",
                    String::from_utf8_lossy(&bytes)
                ))
                .into());
            }
        }
    }

    let engine = state.engine.clone();
    let created = blocking(move || engine.create_index(schema)).await?;
    let status = match created {
        Created::Yes => StatusCode::CREATED,
        Created::AlreadyIdentical => StatusCode::OK,
    };
    Ok((
        status,
        Json(Acknowledged {
            acknowledged: true,
            index,
            created: created == Created::Yes,
        }),
    )
        .into_response())
}

/// Schema and stats.
pub async fn get(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> ApiResult<Json<IndexInfo>> {
    let engine = state.engine.clone();
    let info = blocking(move || engine.index_info(&index)).await?;
    Ok(Json(info))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> ApiResult<Json<Acknowledged>> {
    let engine = state.engine.clone();
    let name = index.clone();
    blocking(move || engine.delete_index(&name)).await?;
    Ok(Json(Acknowledged {
        acknowledged: true,
        index,
        created: false,
    }))
}
