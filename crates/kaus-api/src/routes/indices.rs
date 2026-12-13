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

    // The same path the Elasticsearch-compatible create takes. One
    // implementation, because two of these drifting is exactly how the
    // schema came to reach one node through one route and every node
    // through the other.
    let created = super::create_index_everywhere(&state, &headers, schema).await?;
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
