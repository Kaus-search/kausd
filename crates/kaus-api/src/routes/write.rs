//! Writes. Every one of them becomes a `WriteOp` on the log, applied by the
//! single writer, so none of these handlers has a retry path.

use super::{blocking, parse_json, settle, write_response, AppState, Refresh, WriteParams};
use crate::engine::WriteAck;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::obs;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kaus_core::{CounterOp, DocId, Document, UpdateOp, WriteOp};
use serde::{Deserialize, Serialize};
use std::time::Instant;

fn op_name(op: &WriteOp) -> &'static str {
    match op {
        WriteOp::Index { .. } => "index",
        WriteOp::Update { .. } => "update",
        WriteOp::Delete { .. } => "delete",
        WriteOp::Counters { .. } => "counters",
        WriteOp::DeleteByQuery { .. } => "delete_by_query",
        WriteOp::DocPut { .. } => "doc_put",
        WriteOp::DocDelete { .. } => "doc_delete",
    }
}

fn op_id(op: &WriteOp) -> Option<DocId> {
    match op {
        WriteOp::Index { doc, .. } => Some(doc.id.clone()),
        WriteOp::Update { id, .. }
        | WriteOp::Delete { id }
        | WriteOp::Counters { id, .. }
        | WriteOp::DocPut { id, .. }
        | WriteOp::DocDelete { id } => Some(id.clone()),
        WriteOp::DeleteByQuery { .. } => None,
    }
}

async fn apply(state: &AppState, index: &str, op: WriteOp) -> ApiResult<WriteAck> {
    obs::record_write(index, op_name(&op));
    let engine = state.engine.clone();
    let idx = index.to_string();
    blocking(move || engine.apply(&idx, op)).await
}

/// `POST /v1/indices/{index}/_doc` — index a document, replacing any with the
/// same id.
///
/// With `?if_version=`, the document-store record is written first under that
/// precondition (`0` means "must not exist"), so create-if-absent and
/// compare-and-set are available over HTTP. The two events are appended in order
/// and applied by the one writer.
pub async fn index_doc(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<WriteParams>,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let doc: Document = parse_json(&body)?;
    if doc.id.is_empty() {
        return Err(ApiError::bad_request("document needs a non-empty id"));
    }

    // One HTTP write is one log event, precondition and all. Appending a
    // conditional DocPut and then an Index would write the document-store
    // record twice -- so the version reported would be one behind the version
    // stored -- and a crash between the two appends would replay a document
    // store with no matching index entry.
    let id = doc.id.clone();
    let ack = apply(
        &state,
        &index,
        WriteOp::Index {
            doc,
            if_version: params.if_version,
        },
    )
    .await?;
    settle(&state, &index, ack.offset, refresh).await?;
    Ok(write_response(&index, Some(id), ack, "created", "updated"))
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateBody {
    pub id: DocId,
    #[serde(default)]
    pub ops: Vec<UpdateOp>,
    /// Document to create when the id is absent. Without it, a missing document
    /// is a 404.
    #[serde(default)]
    pub upsert: Option<Document>,
}

/// `POST /v1/indices/{index}/_update` — field-level update, optional upsert.
pub async fn update(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<WriteParams>,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let UpdateBody { id, ops, upsert } = parse_json(&body)?;
    if ops.is_empty() && upsert.is_none() {
        return Err(ApiError::bad_request("update needs at least one op"));
    }
    let ack = apply(
        &state,
        &index,
        WriteOp::Update {
            id: id.clone(),
            ops,
            upsert,
        },
    )
    .await?;
    settle(&state, &index, ack.offset, refresh).await?;
    Ok(write_response(&index, Some(id), ack, "created", "updated"))
}

#[derive(Debug, Clone, Deserialize)]
pub struct CountersBody {
    pub id: DocId,
    pub ops: Vec<CounterOp>,
}

/// `POST /v1/indices/{index}/_counters` — in-place counter ops. No reindex, and
/// no commit needed: counters are read live during scoring.
pub async fn counters(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<WriteParams>,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let CountersBody { id, ops } = parse_json(&body)?;
    if ops.is_empty() {
        return Err(ApiError::bad_request("counters needs at least one op"));
    }
    let ack = apply(
        &state,
        &index,
        WriteOp::Counters {
            id: id.clone(),
            ops,
        },
    )
    .await?;
    settle(&state, &index, ack.offset, refresh).await?;
    Ok(write_response(&index, Some(id), ack, "updated", "updated"))
}

/// `DELETE /v1/indices/{index}/_doc/{id}`.
pub async fn delete_doc(
    State(state): State<AppState>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<WriteParams>,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let ack = apply(&state, &index, WriteOp::Delete { id: id.clone() }).await?;
    settle(&state, &index, ack.offset, refresh).await?;
    Ok(write_response(&index, Some(id), ack, "deleted", "deleted"))
}

#[derive(Debug, Serialize)]
pub struct BulkItem {
    pub item: usize,
    pub op: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<crate::error::ErrorDetail>,
}

#[derive(Debug, Serialize)]
pub struct BulkResponse {
    pub took_ms: u64,
    /// True when any item failed. The rest still applied.
    pub errors: bool,
    pub items: Vec<BulkItem>,
}

/// `POST /v1/indices/{index}/_bulk` — newline-delimited `WriteOp` objects, one
/// per line. A bad item fails that item only; the batch keeps going and the
/// response carries a result per item in request order.
pub async fn bulk(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<WriteParams>,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let started = Instant::now();
    let text = std::str::from_utf8(&body)
        .map_err(|e| ApiError::bad_request(format!("bulk body is not utf-8: {e}")))?;

    // The whole batch runs in one blocking hop.
    //
    // It used to await a `spawn_blocking` per document, so a thousand-document
    // request paid a thousand task hands-off, a thousand WAL lock cycles and a
    // thousand writer-gate acquisitions to do work that is serialised behind one
    // writer anyway. The ops still apply one at a time and in order -- nothing
    // about the write path changed -- they just stop crossing a thread boundary
    // between each one.
    let engine = state.engine.clone();
    let idx = index.clone();
    let text = text.to_string();
    let (items, errors, last_offset) = blocking(move || {
        let mut items: Vec<BulkItem> = Vec::new();
        let mut errors = false;
        let mut last_offset: Option<u64> = None;

        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed: std::result::Result<WriteOp, _> = serde_json::from_str(line);
            let op = match parsed {
                Ok(op) => op,
                Err(e) => {
                    errors = true;
                    let err = ApiError::bad_request(format!("line {}: {e}", n + 1));
                    items.push(BulkItem {
                        item: items.len(),
                        op: "unknown".into(),
                        status: err.status().as_u16(),
                        id: None,
                        offset: None,
                        version: None,
                        error: Some(err.body().error),
                    });
                    continue;
                }
            };
            let name = op_name(&op).to_string();
            let id = op_id(&op);
            obs::record_write(&idx, op_name(&op));
            match engine.apply(&idx, op) {
                Ok(ack) => {
                    last_offset = Some(ack.offset);
                    items.push(BulkItem {
                        item: items.len(),
                        op: name,
                        status: if ack.created { 201 } else { 200 },
                        id,
                        offset: Some(ack.offset),
                        version: ack.version,
                        error: None,
                    });
                }
                Err(e) => {
                    errors = true;
                    let e = ApiError::from(e);
                    items.push(BulkItem {
                        item: items.len(),
                        op: name,
                        status: e.status().as_u16(),
                        id,
                        offset: None,
                        version: None,
                        error: Some(ErrorBody::of(&e.0).error),
                    });
                }
            }
        }
        Ok((items, errors, last_offset))
    })
    .await?;

    if items.is_empty() {
        return Err(ApiError::bad_request("bulk body had no operations"));
    }
    if let Some(offset) = last_offset {
        settle(&state, &index, offset, refresh).await?;
    }

    Ok(Json(BulkResponse {
        took_ms: started.elapsed().as_millis() as u64,
        errors,
        items,
    })
    .into_response())
}

#[derive(Debug, Serialize)]
pub struct Refreshed {
    pub index: String,
    pub refreshed: bool,
}

/// `POST /v1/indices/{index}/_refresh` — commit now. Not in SPEC.md's list;
/// `?refresh=true` covers the same ground per write, but a standalone refresh
/// keeps tests and bulk loaders simple.
pub async fn refresh(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> ApiResult<Json<Refreshed>> {
    settle(&state, &index, 0, Refresh::Now).await?;
    Ok(Json(Refreshed {
        index,
        refreshed: true,
    }))
}
