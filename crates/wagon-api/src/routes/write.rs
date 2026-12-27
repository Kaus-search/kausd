//! Writes. Every one of them becomes a `WriteOp` on the log, applied by the
//! single writer, so none of these handlers has a retry path.

use super::{blocking, parse_json, relay, settle, write_response, AppState, Refresh, WriteParams};
use crate::engine::{Engine, WriteAck};
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::obs;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;
use wagon_core::WagonError;
use wagon_core::{CounterOp, DocId, Document, UpdateOp, WriteOp};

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
        | WriteOp::Delete { id, .. }
        | WriteOp::Counters { id, .. }
        | WriteOp::DocPut { id, .. }
        | WriteOp::DocDelete { id } => Some(id.clone()),
        WriteOp::DeleteByQuery { .. } => None,
    }
}

/// A single-document write as it arrived, for repeating at another node.
struct Arrived<'a> {
    headers: &'a HeaderMap,
    query: Option<&'a str>,
    method: Method,
    /// The path below `/v1/indices/{index}`.
    path: &'a [&'a str],
    body: Bytes,
}

/// Apply a write here, or have the node that leads its shard apply it.
///
/// Answers with the whole response, because in the second case the response is
/// that node's.
async fn apply(
    state: &AppState,
    index: &str,
    op: WriteOp,
    refresh: Refresh,
    results: (&'static str, &'static str),
    arrived: Arrived<'_>,
) -> ApiResult<Response> {
    let request = relay::Request {
        method: arrived.method,
        path: relay::path(&[&["v1", "indices", index], arrived.path].concat()),
        query: arrived.query,
        body: arrived.body,
    };
    if let Some(theirs) = relay::write(state, arrived.headers, index, &op, request).await? {
        return Ok(theirs);
    }
    obs::record_write(index, op_name(&op));
    let id = op_id(&op);
    let engine = state.engine.clone();
    let idx = index.to_string();
    let ack: WriteAck = blocking(move || engine.apply(&idx, op)).await?;
    settle(state, index, ack.offset, refresh).await?;
    Ok(write_response(index, id, ack, results.0, results.1))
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
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let doc: Document = parse_naming_id(&body, || renamed_id(&*state.engine, &index), |v| vec![v])?;
    if doc.id.is_empty() {
        return Err(ApiError::bad_request("document needs a non-empty id"));
    }

    // One HTTP write is one log event, precondition and all. Appending a
    // conditional DocPut and then an Index would write the document-store
    // record twice -- so the version reported would be one behind the version
    // stored -- and a crash between the two appends would replay a document
    // store with no matching index entry.
    apply(
        &state,
        &index,
        WriteOp::Index {
            doc,
            if_version: params.if_version,
        },
        refresh,
        ("created", "updated"),
        Arrived {
            headers: &headers,
            query: query.as_deref(),
            method: Method::POST,
            path: &["_doc"],
            body,
        },
    )
    .await
}

/// The index's id field, when the schema calls it something other than `id`.
fn renamed_id(engine: &dyn Engine, index: &str) -> Option<String> {
    let field = engine.schema_of(index).ok()?.id_field;
    (field != "id").then_some(field)
}

/// Parse a body holding documents, accepting each document's id under the
/// field the schema names for it.
///
/// [`Document`] is the log's format and always carries `id`, and the native
/// routes parsed straight into it. So an index declaring `id_field: "sku"`
/// refused `{"sku": "s1"}` with "missing field `id`", which contradicts its own
/// schema. `id` is still accepted, because that is what every existing client
/// had to send.
///
/// The strict parse runs first and the lenient one only if it fails, so a body
/// that carries `id` costs no schema lookup and no second pass.
fn parse_renamed<T: serde::de::DeserializeOwned>(
    body: &[u8],
    id_field: impl FnOnce() -> Option<String>,
    documents: impl FnOnce(&mut serde_json::Value) -> Vec<&mut serde_json::Value>,
) -> Result<T, String> {
    let strict = match serde_json::from_slice::<T>(body) {
        Ok(parsed) => return Ok(parsed),
        Err(e) => e.to_string(),
    };
    let Some(id_field) = id_field() else {
        return Err(strict);
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Err(strict);
    };
    for doc in documents(&mut value) {
        let Some(doc) = doc.as_object_mut() else {
            continue;
        };
        if doc.contains_key("id") {
            continue;
        }
        match doc.get(&id_field) {
            Some(serde_json::Value::String(id)) => {
                let id = id.clone();
                doc.insert("id".into(), id.into());
            }
            Some(_) => return Err(format!("the id field `{id_field}` must be a string")),
            None => return Err(format!("missing field `{id_field}`, this index's id field")),
        }
    }
    serde_json::from_value(value).map_err(|_| strict)
}

fn parse_naming_id<T: serde::de::DeserializeOwned>(
    body: &[u8],
    id_field: impl FnOnce() -> Option<String>,
    documents: impl FnOnce(&mut serde_json::Value) -> Vec<&mut serde_json::Value>,
) -> ApiResult<T> {
    if body.is_empty() {
        return parse_json(body);
    }
    parse_renamed(body, id_field, documents)
        .map_err(|e| ApiError::bad_request(format!("json: {e}")))
}

/// One line of a native bulk body.
fn parse_bulk_line(line: &str, engine: &dyn Engine, index: &str) -> Result<WriteOp, String> {
    parse_renamed(
        line.as_bytes(),
        || renamed_id(engine, index),
        |v| {
            v.as_object_mut()
                .into_iter()
                .flatten()
                .filter(|(key, value)| (*key == "doc" || *key == "upsert") && value.is_object())
                .map(|(_, value)| value)
                .collect()
        },
    )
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
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let UpdateBody { id, ops, upsert } = parse_naming_id(
        &body,
        || renamed_id(&*state.engine, &index),
        |v| v.get_mut("upsert").into_iter().collect(),
    )?;
    if ops.is_empty() && upsert.is_none() {
        return Err(ApiError::bad_request("update needs at least one op"));
    }
    apply(
        &state,
        &index,
        WriteOp::Update {
            id,
            ops,
            upsert,
            // `WriteParams` has carried this all along and only `_doc`
            // read it, so `_update?if_version=` was accepted and dropped:
            // the caller asked for a guarded read-modify-write and got an
            // unguarded one, reported as success.
            if_version: params.if_version,
        },
        refresh,
        ("created", "updated"),
        Arrived {
            headers: &headers,
            query: query.as_deref(),
            method: Method::POST,
            path: &["_update"],
            body,
        },
    )
    .await
}

#[derive(Debug, Clone, Deserialize)]
pub struct CountersBody {
    pub id: DocId,
    pub ops: Vec<CounterOp>,
}

/// `POST /v1/indices/{index}/_counters` — in-place counter ops. No reindex, and
/// no commit needed: counters are read live during scoring.
///
/// Says `created` the first time a document is counted and `updated` after
/// that, the same distinction `_doc` draws and for the same reason: a client
/// bumping a counter it believed already existed wants to know that it has
/// instead started a new record, which is usually a wrong id. It answered
/// `updated` unconditionally until 1.0.
pub async fn counters(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<WriteParams>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let CountersBody { id, ops } = parse_json(&body)?;
    if ops.is_empty() {
        return Err(ApiError::bad_request("counters needs at least one op"));
    }
    apply(
        &state,
        &index,
        WriteOp::Counters { id, ops },
        refresh,
        ("created", "updated"),
        Arrived {
            headers: &headers,
            query: query.as_deref(),
            method: Method::POST,
            path: &["_counters"],
            body,
        },
    )
    .await
}

/// `DELETE /v1/indices/{index}/_doc/{id}`.
pub async fn delete_doc(
    State(state): State<AppState>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<WriteParams>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    apply(
        &state,
        &index,
        WriteOp::Delete {
            id: id.clone(),
            if_version: params.if_version,
        },
        refresh,
        ("deleted", "deleted"),
        Arrived {
            headers: &headers,
            query: query.as_deref(),
            method: Method::DELETE,
            path: &["_doc", &id],
            body: Bytes::new(),
        },
    )
    .await
}

#[derive(Debug, Serialize, Deserialize)]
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

#[derive(Debug, Serialize, Deserialize)]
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
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let refresh = params.refresh()?;
    let started = Instant::now();
    let text = std::str::from_utf8(&body)
        .map_err(|e| ApiError::bad_request(format!("bulk body is not utf-8: {e}")))?;

    // An index with shards on other nodes takes a different path: its
    // operations have to be sorted by the node that can apply them. The
    // ordinary path below is left exactly as it is, because it is the one
    // almost every request takes and it is tuned for that.
    if state.engine.is_distributed(&index) {
        let from = crate::forward::Peers::already_forwarded(&headers);
        let auth = crate::forward::Peers::authorization(&headers);
        return bulk_across_nodes(&state, &index, text, refresh, started, from, auth).await;
    }

    // The whole request runs in one blocking hop, and its operations reach the
    // engine as one run.
    //
    // It used to await a `spawn_blocking` per document and then call the engine
    // once per document, so a thousand-document request paid a thousand task
    // hand-offs, a thousand index write-lock acquisitions, a thousand log-lock
    // acquisitions and a thousand pushes of the log's buffer to the OS -- to do
    // work that is serialised behind one writer anyway. The ops still apply one
    // at a time and in order, and each still sees what the ones before it did;
    // only the per-operation overhead around that work is now paid once.
    let engine = state.engine.clone();
    let idx = index.clone();
    let text = text.to_string();
    let (items, errors, last_offset) = blocking(move || {
        // One pass to parse, so that the operations that did parse can go to
        // the engine as a single run. A line that does not parse keeps its
        // place in the reply: `slots` is one entry per item in request order,
        // holding either the error to report or the position of that item's
        // result in what the engine sends back.
        enum Slot {
            Parsed { name: String, id: Option<String> },
            Failed { name: String, error: ErrorBody },
        }
        let mut slots: Vec<Slot> = Vec::new();
        let mut ops: Vec<WriteOp> = Vec::new();

        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match parse_bulk_line(line, &*engine, &idx) {
                Ok(op) => {
                    obs::record_write(&idx, op_name(&op));
                    slots.push(Slot::Parsed {
                        name: op_name(&op).to_string(),
                        id: op_id(&op),
                    });
                    ops.push(op);
                }
                Err(e) => {
                    let err = ApiError::bad_request(format!("line {}: {e}", n + 1));
                    slots.push(Slot::Failed {
                        name: "unknown".into(),
                        error: err.body(),
                    });
                }
            }
        }

        let mut acks = engine.apply_batch(&idx, ops).into_iter();
        let mut items: Vec<BulkItem> = Vec::with_capacity(slots.len());
        let mut errors = false;
        let mut last_offset: Option<u64> = None;

        for slot in slots {
            let item = items.len();
            match slot {
                Slot::Failed { name, error } => {
                    errors = true;
                    items.push(BulkItem {
                        item,
                        op: name,
                        status: 400,
                        id: None,
                        offset: None,
                        version: None,
                        error: Some(error.error),
                    });
                }
                Slot::Parsed { name, id } => {
                    // One ack per parsed op, in order: `apply_batch` returns
                    // exactly as many results as it was given operations.
                    let ack = acks.next().ok_or_else(|| {
                        WagonError::Internal(
                            "bulk: the engine returned fewer results than operations".into(),
                        )
                    })?;
                    match ack {
                        Ok(ack) => {
                            last_offset = Some(ack.offset);
                            items.push(BulkItem {
                                item,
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
                                item,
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
    /// Nodes holding shards of this index that could not be refreshed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_nodes: Vec<String>,
}

/// `POST /v1/indices/{index}/_refresh` — commit now. Not in SPEC.md's list;
/// `?refresh=true` covers the same ground per write, but a standalone refresh
/// keeps tests and bulk loaders simple.
pub async fn refresh(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Refreshed>> {
    settle(&state, &index, 0, Refresh::Now).await?;
    let failed_nodes = relay::refresh_peers(&state, &headers, &index).await?;
    Ok(Json(Refreshed {
        index,
        refreshed: failed_nodes.is_empty(),
        failed_nodes,
    }))
}

/// A bulk request against an index whose shards are on more than one node.
///
/// Each operation is placed by the same rule every node uses, the ones for
/// this node are applied here as one run, and the rest are sent on to the
/// node that owns them -- one request per node, not one per document, so a
/// batch split three ways costs three round trips rather than a thousand.
/// The reply is assembled in the caller's order, so a client cannot tell
/// from it which documents went where, only that each was written.
///
/// Each node's group is its own run and so its own atomic unit. That is a
/// real difference from a single-node bulk and the honest thing to say about
/// it is that a bulk spanning nodes can half-succeed: the items carry which
/// ones did, as they always have, but there is no cross-node rollback and
/// nothing here pretends otherwise.
async fn bulk_across_nodes(
    state: &AppState,
    index: &str,
    text: &str,
    refresh: Refresh,
    started: Instant,
    forwarded_by: Option<String>,
    // The caller's credentials, sent on so each peer authorizes the same
    // identity this node did rather than trusting this node.
    authorization: Option<String>,
) -> ApiResult<Response> {
    /// One line of the request, in its original position.
    enum Entry {
        /// Parsed and placed: the line's text, for sending on unchanged.
        Op {
            name: String,
            id: Option<String>,
            line: String,
            op: WriteOp,
        },
        /// Did not parse, or cannot be placed at all.
        Refused { name: String, error: ErrorBody },
    }

    let mut entries: Vec<Entry> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_bulk_line(line, &*state.engine, index) {
            Ok(op) => {
                obs::record_write(index, op_name(&op));
                entries.push(Entry::Op {
                    name: op_name(&op).to_string(),
                    id: op_id(&op),
                    line: line.to_string(),
                    op,
                });
            }
            Err(e) => entries.push(Entry::Refused {
                name: "unknown".into(),
                error: ApiError::bad_request(format!("line {}: {e}", n + 1)).body(),
            }),
        }
    }
    if entries.is_empty() {
        return Err(ApiError::bad_request("bulk body had no operations"));
    }

    // Sort the operations by the node that will apply them. `None` is this
    // one; an error means the operation cannot be placed anywhere and is
    // reported against that item rather than failing the request.
    let mut here: Vec<(usize, WriteOp)> = Vec::new();
    let mut away: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut refused: BTreeMap<usize, ErrorBody> = BTreeMap::new();
    for (slot, entry) in entries.iter().enumerate() {
        let Entry::Op { line, op, .. } = entry else {
            continue;
        };
        match state.engine.route_op_to_peer(index, op) {
            Ok(None) => here.push((slot, op.clone())),
            Ok(Some(url)) => away.entry(url).or_default().push((slot, line.clone())),
            Err(e) => {
                refused.insert(slot, ApiError::from(e).body());
            }
        }
    }

    // A forwarded request is answered where it lands. If this node would send
    // part of it on again, the two nodes are reading different placements and
    // that is worth saying rather than working around.
    if let (Some(sender), false) = (&forwarded_by, away.is_empty()) {
        return Err(ApiError::from(WagonError::Internal(format!(
            "node `{sender}` forwarded a bulk request for index `{index}` here, and \
             this node would forward part of it on again. The two are reading \
             different placements for the index; one of them has a stale schema."
        ))));
    }

    // This node's share, as one run.
    let mut acks: BTreeMap<usize, Result<WriteAck, WagonError>> = BTreeMap::new();
    if !here.is_empty() {
        let engine = state.engine.clone();
        let idx = index.to_string();
        let (slots, ops): (Vec<usize>, Vec<WriteOp>) = here.into_iter().unzip();
        let results = blocking(move || Ok(engine.apply_batch(&idx, ops))).await?;
        for (slot, result) in slots.into_iter().zip(results) {
            acks.insert(slot, result);
        }
    }

    // Everyone else's, one request each, all in flight together: a batch
    // split three ways should cost one round trip, not three in a row.
    let sends = away.into_iter().map(|(url, group)| {
        let peers = state.peers.clone();
        let index = index.to_string();
        let authorization = authorization.clone();
        async move {
            let body: String = group
                .iter()
                .map(|(_, line)| format!("{line}\n"))
                .collect::<Vec<_>>()
                .concat();
            let path = format!("/v1/indices/{index}/_bulk");
            // The refresh goes with it. Without this a `refresh=true` bulk
            // that spanned nodes was committed on the node that received it
            // and left uncommitted on every other -- so the client was told
            // its writes were searchable and half of them were not, with
            // which half depending on the routing keys.
            let query = match refresh {
                Refresh::Now => Some("refresh=true"),
                Refresh::WaitFor => Some("refresh=wait_for"),
                Refresh::No => None,
            };
            let sent = peers
                .forward(
                    &url,
                    &path,
                    query,
                    body.into_bytes().into(),
                    "application/x-ndjson",
                    authorization.as_deref(),
                )
                .await;
            (url, group, sent)
        }
    });
    let answered = futures::future::join_all(sends).await;

    let mut from_peers: BTreeMap<usize, BulkItem> = BTreeMap::new();
    for (_url, group, sent) in answered {
        // A node that could not be reached fails its own operations and
        // nobody else's. Failing the whole request would throw away the work
        // the other nodes did and have already made durable.
        let failed = |message: String| ApiError::from(WagonError::Internal(message)).body().error;
        let (status, bytes) = match sent {
            Ok(answer) => answer,
            Err(e) => {
                for (slot, _) in &group {
                    from_peers.insert(
                        *slot,
                        BulkItem {
                            item: 0,
                            op: "unknown".into(),
                            status: 503,
                            id: None,
                            offset: None,
                            version: None,
                            error: Some(failed(e.clone())),
                        },
                    );
                }
                continue;
            }
        };
        let parsed: Option<BulkResponse> = if status.is_success() {
            serde_json::from_slice(&bytes).ok()
        } else {
            None
        };
        match parsed {
            // The peer answers in the order it was sent, so its items line up
            // with this group's slots one for one.
            Some(response) if response.items.len() == group.len() => {
                for ((slot, _), item) in group.iter().zip(response.items) {
                    from_peers.insert(*slot, item);
                }
            }
            _ => {
                let detail = ApiError::from_peer(status, &bytes);
                for (slot, _) in &group {
                    from_peers.insert(
                        *slot,
                        BulkItem {
                            item: 0,
                            op: "unknown".into(),
                            status: detail.status().as_u16(),
                            id: None,
                            offset: None,
                            version: None,
                            error: Some(ErrorBody::of(&detail.0).error),
                        },
                    );
                }
            }
        }
    }

    // Back into the caller's order.
    let mut items: Vec<BulkItem> = Vec::with_capacity(entries.len());
    let mut errors = false;
    let mut last_offset: Option<u64> = None;
    for (slot, entry) in entries.into_iter().enumerate() {
        let item = items.len();
        let mut push = |mut bi: BulkItem| {
            bi.item = item;
            if bi.error.is_some() {
                errors = true;
            }
            if let Some(offset) = bi.offset {
                last_offset = Some(offset);
            }
            items.push(bi);
        };
        match entry {
            Entry::Refused { name, error } => push(BulkItem {
                item,
                op: name,
                status: 400,
                id: None,
                offset: None,
                version: None,
                error: Some(error.error),
            }),
            Entry::Op { name, id, .. } => {
                if let Some(error) = refused.remove(&slot) {
                    push(BulkItem {
                        item,
                        op: name,
                        status: 400,
                        id,
                        offset: None,
                        version: None,
                        error: Some(error.error),
                    });
                } else if let Some(mut from_peer) = from_peers.remove(&slot) {
                    // Keep this node's view of what the operation was: the
                    // peer reports the same thing, but the names and ids here
                    // came from the caller's own line.
                    from_peer.op = name;
                    if from_peer.id.is_none() {
                        from_peer.id = id;
                    }
                    push(from_peer);
                } else {
                    match acks.remove(&slot) {
                        Some(Ok(ack)) => push(BulkItem {
                            item,
                            op: name,
                            status: if ack.created { 201 } else { 200 },
                            id,
                            offset: Some(ack.offset),
                            version: ack.version,
                            error: None,
                        }),
                        Some(Err(e)) => {
                            let e = ApiError::from(e);
                            push(BulkItem {
                                item,
                                op: name,
                                status: e.status().as_u16(),
                                id,
                                offset: None,
                                version: None,
                                error: Some(ErrorBody::of(&e.0).error),
                            });
                        }
                        None => push(BulkItem {
                            item,
                            op: name,
                            status: 500,
                            id,
                            offset: None,
                            version: None,
                            error: Some(
                                ApiError::from(WagonError::Internal(
                                    "this operation was never routed to a node".into(),
                                ))
                                .body()
                                .error,
                            ),
                        }),
                    }
                }
            }
        }
    }

    // Only this node's own writes can be waited for here; a peer settled its
    // own before answering.
    if let Some(offset) = last_offset {
        settle(state, index, offset, refresh).await?;
    }

    Ok(Json(BulkResponse {
        took_ms: started.elapsed().as_millis() as u64,
        errors,
        items,
    })
    .into_response())
}
