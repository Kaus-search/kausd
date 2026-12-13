//! The Elasticsearch-compatible surface.
//!
//! These routes exist so that a client written for Elasticsearch -- a framework
//! integration, an official language client, whatever tooling is already in
//! place -- can be pointed at Kaus without being rewritten first. They are a
//! translation, not a second engine: every one of them reduces to the same calls
//! the native `/v1` routes make.
//!
//! Two things are worth knowing about the shape of this file.
//!
//! The first is that **every path here is unprefixed**, because that is where
//! Elasticsearch clients look: `POST /things/_search`, not `/v1/...`. That makes
//! `/{index}` a very greedy route, so the fixed paths are registered first and
//! the catch-alls check for a leading underscore before treating a segment as an
//! index name.
//!
//! The second is that **nothing here is allowed to guess**. Where Kaus cannot
//! express what was asked, the request fails with a message naming the clause.
//! A compatibility layer that drops an unrecognised filter returns a plausible
//! page of the wrong documents, and the caller has no way to tell.

use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, Query as UrlQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kaus_core::{DocId, KausError, WriteOp};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{blocking, AppState};
use crate::error::{ApiError, ApiResult};
use crate::es_aliases::{self, AliasAction};

/// Kaus's own name for the document id when a schema does not say otherwise.
const DEFAULT_ID_FIELD: &str = "id";

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::from(KausError::BadRequest(msg.into()))
}

/// The instant this request began, for resolving date math.
///
/// Read once per request so that `now` means the same millisecond in every
/// clause of it. Two bounds of one range that disagreed about when "now" was
/// would describe a window nobody asked for.
fn request_ctx() -> kaus_es::query::Ctx {
    kaus_es::query::Ctx::default()
}

/// `GET /_cluster/health` and `GET /_cluster/health/{index}`
pub async fn cluster_health(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let engine = state.engine.clone();
    let census = blocking(move || engine.census()).await?;

    // Which of the nodes the placements name can be reached. Asked here and
    // now rather than remembered, because a cached answer to this question
    // is the one thing worse than no answer: it would report a node healthy
    // for as long as the cache lived after it went.
    //
    // This fans out, so it is not the endpoint a kubelet should poll --
    // `/healthz` is, and it answers from this node alone. This one is for a
    // person or a dashboard asking about the cluster.
    let mut named: std::collections::BTreeSet<&str> = Default::default();
    for index in &census {
        for shard in &index.shards {
            named.extend(shard.iter().map(String::as_str));
        }
    }
    let me = state.peers.node_id().to_string();
    let urls: std::collections::BTreeMap<String, String> =
        state.engine.peer_nodes().into_iter().collect();

    let probes = named.iter().filter(|node| **node != me).map(|node| {
        let node = (*node).to_string();
        let url = urls.get(&node).cloned();
        let peers = state.peers.clone();
        async move {
            let Some(url) = url else {
                // Named by a placement and not configured as a peer.
                // Unreachable by definition, and worth showing as such.
                return (node, false);
            };
            let ok = peers.reachable(&url).await;
            (node, ok)
        }
    });
    let mut up: std::collections::BTreeMap<String, bool> = futures::future::join_all(probes)
        .await
        .into_iter()
        .collect();
    up.insert(me, true);

    let mut shards = Vec::new();
    for index in &census {
        for copies in &index.shards {
            let available = copies.iter().filter(|n| up.get(*n) == Some(&true)).count();
            shards.push(kaus_es::response::ShardHealth {
                available,
                missing: copies.len() - available,
                leader_available: copies.first().is_some_and(|n| up.get(n) == Some(&true)),
            });
        }
    }
    let nodes = up.values().filter(|ok| **ok).count();
    Ok(Json(kaus_es::response::cluster_health(
        "kaus", nodes, &shards,
    )))
}

/// `HEAD /{index}` -- does this index, or an alias to it, exist?
pub async fn head_index(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    if name.starts_with('_') {
        return Err(bad(format!("`{name}` is not an index name")));
    }
    Ok(if exists(&state, &name).await? {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    })
}

async fn exists(state: &AppState, name: &str) -> ApiResult<bool> {
    if state.aliases.is_alias(name) {
        return Ok(true);
    }
    let engine = state.engine.clone();
    let want = name.to_string();
    let indices = blocking(move || engine.list_indices()).await?;
    Ok(indices.contains(&want))
}

/// `PUT /{index}` -- create an index from an Elasticsearch mapping.
///
/// The mapping is translated by `kaus_schema::opensearch`, which refuses what it
/// cannot represent rather than dropping it. Anything it could only approximate
/// is reported in the response under `kaus_notes`, so a caller that looks learns
/// what changed and one that does not is still not misled about what matched.
pub async fn put_index(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    if name.starts_with('_') {
        return Err(bad(format!("`{name}` is not an index name")));
    }
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };

    // Searchkick and friends send `{"settings": ..., "mappings": {...}}`.
    let id_field = raw
        .get("kaus")
        .and_then(|k| k.get("id_field"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_ID_FIELD)
        .to_string();

    let translation = kaus_schema::opensearch::translate(&name, &id_field, &raw)
        .map_err(|e| bad(format!("cannot translate the mapping: {e}")))?;

    let notes: Vec<Value> = translation
        .unsupported
        .iter()
        .map(|u| json!({"field": u.field, "type": u.source_type, "dropped": true, "reason": u.reason}))
        .chain(translation.approximations.iter().map(|u| {
            json!({"field": u.field, "type": u.source_type, "dropped": false, "reason": u.reason})
        }))
        .collect();

    // Aliases given at creation time, which is how an index is born live.
    let alias_names: Vec<String> = raw
        .get("aliases")
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();

    let engine = state.engine.clone();
    let schema = translation.schema;
    let created = blocking(move || engine.create_index(schema)).await?;

    if !alias_names.is_empty() {
        let actions: Vec<AliasAction> = alias_names
            .into_iter()
            .map(|alias| AliasAction::Add {
                index: name.clone(),
                alias,
            })
            .collect();
        state.aliases.apply(&actions)?;
    }

    let mut out = json!({
        "acknowledged": true,
        "shards_acknowledged": true,
        "index": name,
    });
    if !notes.is_empty() {
        // Named so it cannot be mistaken for something Elasticsearch returns.
        out["kaus_notes"] = Value::Array(notes);
    }
    let _ = created;
    Ok((StatusCode::OK, Json(out)).into_response())
}

/// `DELETE /{index}`
pub async fn delete_index(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    if name.starts_with('_') {
        return Err(bad(format!("`{name}` is not an index name")));
    }
    for index in state.aliases.resolve(&name) {
        let engine = state.engine.clone();
        let target = index.clone();
        blocking(move || engine.delete_index(&target)).await?;
        state.aliases.drop_index(&index)?;
    }
    Ok(Json(json!({"acknowledged": true})))
}

/// `GET /{index}` -- settings, mappings and aliases together.
pub async fn get_index(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut out = serde_json::Map::new();
    for index in state.aliases.resolve(&name) {
        let engine = state.engine.clone();
        let target = index.clone();
        let info = blocking(move || engine.index_info(&target)).await?;
        let aliases: serde_json::Map<String, Value> = state
            .aliases
            .for_index(&index)
            .into_iter()
            .map(|a| (a, json!({})))
            .collect();
        out.insert(
            index.clone(),
            json!({
                "aliases": aliases,
                "mappings": mappings_of(&info.schema),
                "settings": settings_of(&index),
            }),
        );
    }
    if out.is_empty() {
        return Err(not_found(&name));
    }
    Ok(Json(Value::Object(out)))
}

/// `GET /{index}/_mapping`
pub async fn get_mapping(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut out = serde_json::Map::new();
    for index in state.aliases.resolve(&name) {
        let engine = state.engine.clone();
        let target = index.clone();
        let info = blocking(move || engine.index_info(&target)).await?;
        out.insert(index, json!({"mappings": mappings_of(&info.schema)}));
    }
    if out.is_empty() {
        return Err(not_found(&name));
    }
    Ok(Json(Value::Object(out)))
}

/// `GET /{index}/_settings`
pub async fn get_settings(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut out = serde_json::Map::new();
    for index in state.aliases.resolve(&name) {
        // Asked for before a reindex, to copy the old index's settings onto the
        // new one. Kaus has no shards or replicas, but the numbers must be there
        // and must be honest: one of each, because there is one machine.
        out.insert(index.clone(), json!({"settings": settings_of(&index)}));
    }
    Ok(Json(Value::Object(out)))
}

fn settings_of(index: &str) -> Value {
    json!({
        "index": {
            "number_of_shards": "1",
            "number_of_replicas": "0",
            "provided_name": index,
        }
    })
}

/// Kaus's schema written back out as an Elasticsearch mapping.
///
/// This is read by clients deciding whether a field can be aggregated or sorted,
/// so the types have to reflect what Kaus will actually do, not what was
/// originally sent.
fn mappings_of(schema: &kaus_core::IndexSchema) -> Value {
    let mut props = serde_json::Map::new();
    for def in &schema.fields {
        props.insert(def.name.clone(), json!({"type": es_type(def)}));
    }
    json!({"properties": props})
}

fn es_type(def: &kaus_core::FieldDef) -> &'static str {
    use kaus_core::FieldType;
    match &def.ftype {
        FieldType::Text { .. } => "text",
        FieldType::Keyword { .. } => "keyword",
        FieldType::I64 => "long",
        FieldType::U64 => "unsigned_long",
        FieldType::F64 => "double",
        FieldType::Bool => "boolean",
        FieldType::Date => "date",
        FieldType::Json => "object",
    }
}

fn not_found(name: &str) -> ApiError {
    ApiError::from(KausError::IndexNotFound(format!("no such index [{name}]")))
}

/// `GET /_alias`, `GET /_alias/{name}`, `GET /{index}/_alias`
pub async fn get_aliases(State(state): State<AppState>) -> Json<Value> {
    // Keyed by index, each with its aliases: the shape clients expect.
    let mut by_index: serde_json::Map<String, Value> = serde_json::Map::new();
    for (alias, targets) in state.aliases.all() {
        for index in targets {
            let entry = by_index
                .entry(index)
                .or_insert_with(|| json!({"aliases": {}}));
            entry["aliases"][&alias] = json!({});
        }
    }
    Json(Value::Object(by_index))
}

/// `GET /_alias/{name}` -- only the indices that alias points at.
pub async fn get_alias(
    State(state): State<AppState>,
    Path(alias): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut out = serde_json::Map::new();
    for index in state.aliases.all().get(&alias).cloned().unwrap_or_default() {
        out.insert(index, json!({"aliases": {alias.clone(): {}}}));
    }
    if out.is_empty() {
        return Err(ApiError::from(KausError::IndexNotFound(format!(
            "alias [{alias}] missing"
        ))));
    }
    Ok(Json(Value::Object(out)))
}

/// `HEAD /_alias/{name}`
pub async fn head_alias(State(state): State<AppState>, Path(alias): Path<String>) -> StatusCode {
    if state.aliases.is_alias(&alias) {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

/// `POST /_aliases` -- the atomic swap a reindex turns on.
pub async fn post_aliases(State(state): State<AppState>, body: Bytes) -> ApiResult<Json<Value>> {
    let raw: Value = serde_json::from_slice(&body)?;
    let actions = es_aliases::parse_actions(&raw)?;

    // `remove_index` deletes the index as well as the alias entry.
    let to_delete: Vec<String> = actions
        .iter()
        .filter_map(|a| match a {
            AliasAction::RemoveIndex { index } => Some(index.clone()),
            _ => None,
        })
        .collect();

    state.aliases.apply(&actions)?;
    for index in to_delete {
        let engine = state.engine.clone();
        // An index already gone is not a failure here: the caller asked for it
        // to be absent, and it is.
        let _ = blocking(move || engine.delete_index(&index)).await;
    }
    Ok(Json(json!({"acknowledged": true})))
}

#[derive(Debug, Deserialize, Default)]
pub struct RefreshParams {
    #[serde(default)]
    pub refresh: Option<String>,
}

/// `POST /{index}/_refresh`
pub async fn refresh(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    for index in state.aliases.resolve(&name) {
        let engine = state.engine.clone();
        blocking(move || engine.refresh(&index)).await?;
    }
    Ok(Json(json!({
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    })))
}

/// `POST /{index}/_search` and `GET /{index}/_search`
pub async fn search(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    let index = state.aliases.resolve_one(&name)?;
    let mut req = kaus_es::search::translate_search_at(&index, &raw, &request_ctx())?;
    if req.timeout_ms.is_none() {
        req.timeout_ms = Some(state.default_timeout_ms);
    }
    // Elasticsearch always reports a total; Kaus only counts past the window
    // when asked, so a client reading `hits.total.value` gets the real number.
    req.track_total_hits = true;
    // `?routing=` sends the search to the one shard that can hold the
    // matching documents, as it does in Elasticsearch. On an unsharded index
    // it means nothing and is ignored, which is also what happens there.
    req.routing = params.get("routing").cloned();

    let engine = state.engine.clone();
    let started = Instant::now();
    let deadline = req
        .timeout_ms
        .map(|ms| started + std::time::Duration::from_millis(ms));
    // `?scroll=1m` asks for a walk over the whole result set that keeps seeing
    // the index as it was now, rather than a single page of it.
    state.limits.check(&req)?;
    if let Some(ttl) = params.get("scroll") {
        let ttl = scroll_ttl_ms(ttl)?;
        let (resp, id) = blocking(move || engine.scroll_start(&req, ttl, deadline)).await?;
        let mut out = kaus_es::response::search(&name, &resp);
        with_scroll_id(&mut out, &id);
        return Ok(Json(out));
    }
    // Across nodes by the same path the native route takes. Going straight
    // to the local engine here meant an Elasticsearch client searching a
    // distributed index without a routing key was refused, while the same
    // search through `/v1` was answered -- so Kaus was a drop-in
    // replacement only for callers who knew to stop being one.
    //
    // The defaults match the native route: global IDF on, partial results
    // off. `search_type` and `allow_partial_search_results` are read from
    // the query string, where an Elasticsearch client would put them.
    let opts = crate::routes::read::scatter_from(
        params.get("search_type").map(String::as_str),
        params
            .get("allow_partial_search_results")
            .map(String::as_str),
    )?;
    let authorization = crate::forward::Peers::authorization(&headers);
    let forwarded_by = crate::forward::Peers::already_forwarded(&headers);
    let resp = crate::routes::read::run_search_from(&state, req, forwarded_by, authorization, opts)
        .await?
        .0;
    Ok(Json(kaus_es::response::search(&name, &resp)))
}

/// How long a scroll is held when the caller does not say.
const DEFAULT_SCROLL_TTL_MS: u64 = 60_000;

/// The longest a scroll is held, whatever was asked for. A scroll pins the
/// index files it started with, so an unbounded one leaks disk until restart.
const MAX_SCROLL_TTL_MS: u64 = 24 * 3_600_000;

fn scroll_ttl_ms(raw: &str) -> Result<u64, ApiError> {
    let ms = kaus_es::search::parse_duration_ms(raw)
        .map_err(|e| bad(format!("cannot read the scroll time {raw:?}: {e}")))?;
    Ok(ms.clamp(1, MAX_SCROLL_TTL_MS))
}

fn with_scroll_id(out: &mut Value, id: &str) {
    if let Some(o) = out.as_object_mut() {
        o.insert("_scroll_id".into(), json!(id));
    }
}

/// `POST /_search/scroll` and `GET /_search/scroll` -- the next page of a walk.
pub async fn scroll(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    let id = raw
        .get("scroll_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| params.get("scroll_id").cloned())
        .ok_or_else(|| bad("a scroll needs a `scroll_id`, in the body or the query string"))?;
    let ttl = match raw
        .get("scroll")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| params.get("scroll").cloned())
    {
        Some(v) => scroll_ttl_ms(&v)?,
        None => DEFAULT_SCROLL_TTL_MS,
    };

    let engine = state.engine.clone();
    let asked = id.clone();
    let (resp, index) = blocking(move || engine.scroll_next(&asked, ttl, None)).await?;
    let mut out = kaus_es::response::search(&index, &resp);
    with_scroll_id(&mut out, &id);
    Ok(Json(out))
}

/// `DELETE /_search/scroll` and `DELETE /_search/scroll/{scroll_id}` -- let a
/// walk go, and with it the index files it was holding.
pub async fn clear_scroll(
    State(state): State<AppState>,
    path: Option<Path<String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or(json!({}))
    };

    // The id can arrive in the path or the body, and the body's may be one
    // string or a list of them. `_all` clears the lot, as it does elsewhere.
    let mut ids: Vec<String> = Vec::new();
    if let Some(Path(p)) = path {
        ids.push(p);
    }
    match raw.get("scroll_id") {
        Some(Value::String(one)) => ids.push(one.clone()),
        Some(Value::Array(many)) => {
            ids.extend(many.iter().filter_map(Value::as_str).map(str::to_string))
        }
        _ => {}
    }

    let engine = state.engine.clone();
    let freed = if ids.iter().any(|i| i == "_all") {
        blocking(move || engine.scroll_clear_all()).await?
    } else {
        blocking(move || {
            let mut n = 0usize;
            for id in &ids {
                if engine.scroll_clear(id)? {
                    n += 1;
                }
            }
            Ok(n)
        })
        .await?
    };

    Ok(Json(json!({ "succeeded": true, "num_freed": freed })))
}

/// `POST /{index}/_count`
pub async fn count(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    let index = state.aliases.resolve_one(&name)?;
    let query = match raw.get("query") {
        Some(q) => kaus_es::query::translate_query_at(q, &request_ctx())?,
        None => kaus_core::Query::MatchAll,
    };
    let engine = state.engine.clone();
    state.limits.check_query(&query)?;
    let total = blocking(move || engine.count(&index, &query)).await?;
    Ok(Json(json!({
        "count": total,
        "_shards": {"total": 1, "successful": 1, "skipped": 0, "failed": 0}
    })))
}

/// `POST /_bulk` -- every action must name its own index.
pub async fn bulk(
    State(state): State<AppState>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    bulk_inner(state, None, params, body).await
}

/// `POST /{index}/_bulk` -- actions may leave the index to the path.
pub async fn bulk_for_index(
    State(state): State<AppState>,
    Path(index): Path<String>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    bulk_inner(state, Some(index), params, body).await
}

/// Declare every field this batch needs that its index does not have yet.
///
/// Grouped by index and applied in one call each, because adding a field
/// rebuilds the index: a batch introducing thirty new fields should cost one
/// rebuild, not thirty. An index this batch cannot resolve is skipped rather
/// than failed here -- the per-item loop reports that properly, against the
/// item it belongs to.
async fn declare_missing_fields(
    state: &AppState,
    default_index: &Option<String>,
    ops: &[kaus_es::bulk::BulkOp],
) -> ApiResult<()> {
    use std::collections::BTreeMap;

    let mut by_index: BTreeMap<String, Vec<&serde_json::Map<String, Value>>> = BTreeMap::new();
    for op in ops {
        let Some(named) = op.index.clone().or_else(|| default_index.clone()) else {
            continue;
        };
        let Ok(target) = state.aliases.resolve_one(&named) else {
            continue;
        };
        if let Some(obj) = op.doc.as_ref().and_then(|d| d.as_object()) {
            by_index.entry(target).or_default().push(obj);
        }
    }

    for (index, docs) in by_index {
        let engine = state.engine.clone();
        let target = index.clone();
        let Ok(info) = blocking(move || engine.index_info(&target)).await else {
            // The index does not exist; the per-item loop says so.
            continue;
        };
        let mut schema = info.schema;
        let mut additions = Vec::new();
        for doc in docs {
            let missing = kaus_es::dynamic::missing_fields(&schema, doc)?;
            if !missing.is_empty() {
                schema.fields.extend(missing.iter().cloned());
                additions.extend(missing);
            }
        }
        if !additions.is_empty() {
            let engine = state.engine.clone();
            blocking(move || engine.add_fields(&index, additions)).await?;
        }
    }
    Ok(())
}

async fn bulk_inner(
    state: AppState,
    default_index: Option<String>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let text =
        std::str::from_utf8(&body).map_err(|e| bad(format!("the bulk body is not UTF-8: {e}")))?;
    let ops = kaus_es::bulk::parse(text)?;

    let started = Instant::now();
    let mut items = Vec::with_capacity(ops.len());
    let mut errored = false;
    let mut touched: Vec<String> = Vec::new();

    // Dynamic mapping, once for the batch rather than once per document.
    // Adding a field rebuilds the index, so a thousand documents that between
    // them introduce thirty fields should cost one rebuild, not thirty.
    declare_missing_fields(&state, &default_index, &ops).await?;

    for op in ops {
        let named = op
            .index
            .clone()
            .or_else(|| default_index.clone())
            .ok_or_else(|| bad("a bulk action names no index, and neither did the path"))?;
        let target = state.aliases.resolve_one(&named)?;
        if !touched.contains(&target) {
            touched.push(target.clone());
        }

        let result = apply_one(&state, &target, &op).await;
        let action = op.action.as_str();
        match result {
            Ok(id) => items.push(json!({action: {
                "_index": named, "_id": id, "_version": 1,
                "result": result_word(op.action),
                "status": if op.action == kaus_es::bulk::Action::Delete { 200 } else { 201 },
                "_shards": {"total": 1, "successful": 1, "failed": 0}
            }})),
            Err(e) => {
                errored = true;
                // The item carries its own error type, not a blanket one: a
                // client has to be able to tell "this index does not exist yet",
                // which it fixes by creating it, from "this document is wrong",
                // which it cannot fix by retrying.
                let status = e.status().as_u16();
                let kind = es_error_type(crate::error::error_type(&e.0));
                let reason = e.0.to_string();
                items.push(json!({action: {
                    "_index": named,
                    "_id": op.id,
                    "status": status,
                    "error": {"type": kind, "reason": reason}
                }}));
            }
        }
    }

    // `?refresh=true` means the caller wants to search what it just wrote.
    if matches!(
        params.refresh.as_deref(),
        Some("true") | Some("wait_for") | Some("")
    ) {
        for index in touched {
            let engine = state.engine.clone();
            blocking(move || engine.refresh(&index)).await?;
        }
    }

    Ok(Json(json!({
        "took": started.elapsed().as_millis() as u64,
        "errors": errored,
        "items": items
    })))
}

fn result_word(action: kaus_es::bulk::Action) -> &'static str {
    use kaus_es::bulk::Action;
    match action {
        Action::Index | Action::Create => "created",
        Action::Update => "updated",
        Action::Delete => "deleted",
    }
}

/// Turn one bulk operation into a Kaus write.
async fn apply_one(state: &AppState, index: &str, op: &kaus_es::bulk::BulkOp) -> ApiResult<String> {
    use kaus_es::bulk::Action;

    let mut schema = {
        let engine = state.engine.clone();
        let target = index.to_string();
        let info = blocking(move || engine.index_info(&target)).await?;
        info.schema.clone()
    };
    let id_field = schema.id_field.clone();

    // Dynamic mapping: Elasticsearch adds a field the first time it sees one,
    // and clients rely on it. Kaus will not take a field it was not told about,
    // and there is no second chance -- an undeclared value is not kept anywhere
    // for a later rebuild to find -- so the schema grows before the write, not
    // after it.
    if let Some(obj) = op.doc.as_ref().and_then(|d| d.as_object()) {
        let missing = kaus_es::dynamic::missing_fields(&schema, obj)?;
        if !missing.is_empty() {
            let engine = state.engine.clone();
            let target = index.to_string();
            let add = missing.clone();
            blocking(move || engine.add_fields(&target, add)).await?;
            schema.fields.extend(missing);
        }
    }

    match op.action {
        Action::Delete => {
            let id = op
                .id
                .clone()
                .ok_or_else(|| bad("a bulk delete needs an `_id`"))?;
            let engine = state.engine.clone();
            let target = index.to_string();
            let did = DocId::from(id.clone());
            blocking(move || engine.apply(&target, WriteOp::Delete { id: did })).await?;
            Ok(id)
        }
        Action::Index | Action::Create | Action::Update => {
            let doc = op
                .doc
                .clone()
                .ok_or_else(|| bad("this bulk action needs a document"))?;
            let obj = doc
                .as_object()
                .ok_or_else(|| bad("a bulk document must be an object"))?;

            // The id may be on the action line, in the document under the
            // schema's id field, or under Elasticsearch's `_id`.
            let id = op
                .id
                .clone()
                .or_else(|| obj.get(&id_field).and_then(value_as_id))
                .or_else(|| obj.get("_id").and_then(value_as_id))
                .ok_or_else(|| {
                    bad(format!(
                        "this bulk action has no id: give `_id` on the action line, \
                         or `{id_field}` in the document"
                    ))
                })?;

            let mut fields = std::collections::BTreeMap::new();
            for (k, v) in obj {
                // Elasticsearch's own metadata is not document content.
                if k.starts_with('_') {
                    continue;
                }
                // A null in a field nothing has declared is dropped rather
                // than carried. Elasticsearch does not index a null and does not
                // add a field for one, so a column that is empty in every
                // document it has seen simply does not exist yet -- and passing
                // the key on would mean refusing the document over a value that
                // says nothing.
                if v.is_null() && !schema.fields.iter().any(|f| f.name == *k) {
                    continue;
                }
                // Elasticsearch coerces a value to the field's declared type,
                // and applications rely on it: a `keyword` field sent `true` is
                // indexed as `"true"`. Doing it here keeps the engine strict
                // while the document crosses unchanged.
                fields.insert(k.clone(), kaus_es::coerce::value_for(&schema, k, v)?);
            }
            // One value indexed several ways: a document carries `title`, and
            // the mapping's `title.analyzed` and `title.keyword` are filled from
            // it, exactly as OpenSearch would. A search library's queries name
            // the subfields and never the parent, so without this they would
            // match nothing.
            kaus_es::coerce::derive_multi_fields(&schema, obj, &mut fields)?;

            // The id must also be present as the schema's id field, which is
            // what Kaus searches and sorts on. It goes through the same
            // conversion, because a numeric id belongs in a numeric field as a
            // number rather than as the string it arrived on the wire as.
            fields.insert(
                id_field.clone(),
                kaus_es::coerce::value_for(
                    &schema,
                    &id_field,
                    &serde_json::Value::String(id.clone()),
                )?,
            );

            let document = kaus_core::doc::Document {
                id: DocId::from(id.clone()),
                fields,
            };
            let engine = state.engine.clone();
            let target = index.to_string();
            blocking(move || {
                engine.apply(
                    &target,
                    WriteOp::Index {
                        doc: document,
                        if_version: None,
                    },
                )
            })
            .await?;
            Ok(id)
        }
    }
}

fn value_as_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `GET /{index}/_doc/{id}`
pub async fn get_doc(
    State(state): State<AppState>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let index = state.aliases.resolve_one(&name)?;
    let engine = state.engine.clone();
    let target = index.clone();
    let did = DocId::from(id.clone());
    let found = blocking(move || engine.doc_get(&target, &did)).await?;
    Ok(match found {
        Some(doc) => (
            StatusCode::OK,
            Json(json!({
                "_index": name, "_id": id, "_version": doc.version,
                "found": true, "_source": doc.source
            })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"_index": name, "_id": id, "found": false})),
        )
            .into_response(),
    })
}

/// `PUT /{index}/_doc/{id}` and `POST /{index}/_doc/{id}`
pub async fn put_doc(
    State(state): State<AppState>,
    Path((name, id)): Path<(String, String)>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let doc: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let op = kaus_es::bulk::BulkOp {
        action: kaus_es::bulk::Action::Index,
        index: Some(index.clone()),
        id: Some(id.clone()),
        doc: Some(doc),
    };
    apply_one(&state, &index, &op).await?;
    if params.refresh.is_some() {
        let engine = state.engine.clone();
        blocking(move || engine.refresh(&index)).await?;
    }
    Ok(Json(json!({
        "_index": name, "_id": id, "_version": 1, "result": "created",
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    })))
}

/// `DELETE /{index}/_doc/{id}`
pub async fn delete_doc(
    State(state): State<AppState>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let index = state.aliases.resolve_one(&name)?;
    let engine = state.engine.clone();
    let did = DocId::from(id.clone());
    blocking(move || engine.apply(&index, WriteOp::Delete { id: did })).await?;
    Ok(Json(json!({
        "_index": name, "_id": id, "result": "deleted",
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    })))
}

/// `POST /{index}/_delete_by_query`
pub async fn delete_by_query(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = serde_json::from_slice(&body)?;
    let query = match raw.get("query") {
        Some(q) => kaus_es::query::translate_query_at(q, &request_ctx())?,
        None => {
            return Err(bad(
                "`_delete_by_query` with no query would delete everything; send \
                 `{\"query\": {\"match_all\": {}}}` if that is what you mean",
            ))
        }
    };
    let index = state.aliases.resolve_one(&name)?;
    let engine = state.engine.clone();
    let before = {
        let e = state.engine.clone();
        let i = index.clone();
        let q = query.clone();
        blocking(move || e.count(&i, &q)).await?
    };
    blocking(move || engine.apply(&index, WriteOp::DeleteByQuery { query })).await?;
    Ok(Json(json!({
        "took": 0, "timed_out": false, "deleted": before,
        "total": before, "failures": []
    })))
}

/// `POST /_search` -- a search across every index.
///
/// Elasticsearch searches all indices when none is named. Kaus searches one
/// index at a time, and quietly searching only the first would be a wrong
/// answer rather than a missing feature, so this says what to do instead.
pub async fn search_all(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let engine = state.engine.clone();
    let indices = blocking(move || engine.list_indices()).await?;
    Err(bad(format!(
        "Kaus searches one index at a time, so `/_search` across all of them is \
         not supported. Name the index: /<index>/_search. Available: {}",
        if indices.is_empty() {
            "none yet".to_string()
        } else {
            indices.join(", ")
        }
    )))
}

/// `PUT /{index}/_mapping` -- adding fields to an index that already exists.
///
/// Kaus fixes a schema when the index is created: the field types decide how
/// documents were tokenised and stored, and nothing already written can be
/// reinterpreted under a new type. Elasticsearch allows new fields to be added,
/// and a client that relies on it would quietly index into fields that are not
/// searchable, so this refuses and names the way round it.
pub async fn put_mapping(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    let index = state.aliases.resolve_one(&name)?;

    // The body is a mapping, so it is translated exactly as one -- the same
    // code, and so the same decisions about what each Elasticsearch type means,
    // that `PUT /{index}` goes through.
    let engine = state.engine.clone();
    let target = index.clone();
    let info = blocking(move || engine.index_info(&target)).await?;

    // The id field is the one the index already has: a mapping update adds
    // fields, it does not choose a new key for documents already written.
    let translated = kaus_schema::opensearch::translate(&index, &info.schema.id_field, &raw)
        .map_err(|e| bad(format!("cannot translate the mapping: {e}")))?;

    // Only the genuinely new fields are sent on. The engine refuses a field
    // redefined differently, which is the right answer: what is already written
    // means the old thing, and rereading it under a new type would be a guess.
    let additions: Vec<_> = translated
        .schema
        .fields
        .into_iter()
        .filter(|f| !info.schema.fields.iter().any(|e| e.name == f.name))
        .collect();

    if !additions.is_empty() {
        let engine = state.engine.clone();
        let target = index.clone();
        blocking(move || engine.add_fields(&target, additions)).await?;
    }

    let notes: Vec<Value> = translated
        .unsupported
        .iter()
        .map(|u| json!({"field": u.field, "type": u.source_type, "dropped": true, "reason": u.reason}))
        .chain(translated.approximations.iter().map(|u| {
            json!({"field": u.field, "type": u.source_type, "dropped": false, "reason": u.reason})
        }))
        .collect();

    let mut out = json!({"acknowledged": true});
    if !notes.is_empty() {
        out["kaus_notes"] = json!(notes);
    }
    Ok(Json(out))
}

/// `PUT /{index}/_settings`
///
/// Every setting Elasticsearch takes here is about shards, replicas, refresh
/// intervals or allocation. Kaus is one machine that refreshes when asked, so
/// there is nothing to set -- and accepting the call silently would let a caller
/// believe it had changed something.
pub async fn put_settings(Path(name): Path<String>, body: Bytes) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    // The settings a reindex copies across are about shard counts, which are
    // already what they are going to be. Accepting those is honest; anything
    // else is not.
    let harmless = [
        "number_of_replicas",
        "refresh_interval",
        "max_result_window",
    ];
    let settings = raw.get("index").unwrap_or(&raw);
    if let Some(obj) = settings.as_object() {
        let unknown: Vec<&String> = obj
            .keys()
            .filter(|k| !harmless.contains(&k.as_str()))
            .collect();
        if !unknown.is_empty() {
            return Err(bad(format!(
                "`{name}`: Kaus has no {} setting. It runs on one machine with one \
                 shard and no replicas, and refreshes when you ask it to",
                unknown
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(Json(json!({"acknowledged": true})))
}

/// `POST /{index}/_doc` -- index a document and let the server pick the id.
pub async fn post_doc(
    State(state): State<AppState>,
    Path(name): Path<String>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let doc: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let op = kaus_es::bulk::BulkOp {
        action: kaus_es::bulk::Action::Index,
        index: Some(index.clone()),
        id: None,
        doc: Some(doc),
    };
    // No id on the line and none in the document is an error here rather than a
    // generated one: a document Kaus cannot be asked for again is not useful,
    // and a client that meant to send an id should hear about it.
    let id = apply_one(&state, &index, &op).await?;
    if params.refresh.is_some() {
        let engine = state.engine.clone();
        blocking(move || engine.refresh(&index)).await?;
    }
    Ok(Json(json!({
        "_index": name, "_id": id, "_version": 1, "result": "created",
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    })))
}

/// Rewrite error bodies on the Elasticsearch surface into Elasticsearch's shape.
///
/// Kaus answers an error with `{"error": {"type": ..., "message": ...}}`. Every
/// Elasticsearch client reads `error.type` and `error.reason` instead, and
/// several decide what to do from `error.type` alone -- Searchkick tells an
/// index that does not exist apart from a query it cannot parse that way. A
/// client that finds neither key treats the failure as unknown and often as
/// retryable, so a clear message would be turned into a retry loop.
///
/// Rather than make every handler in this file return a second envelope, the
/// translation happens once, here, on the way out -- and only for paths this
/// module serves, so the native API keeps its own shape.
pub async fn envelope(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let is_native = {
        let p = req.uri().path();
        p.starts_with("/v1/")
            || p == "/healthz"
            || p == "/readyz"
            || p == "/metrics"
            || p == "/openapi.yaml"
    };
    let resp = next.run(req).await;
    if is_native || resp.status().is_success() || resp.status().is_redirection() {
        return resp;
    }

    let (parts, body) = resp.into_parts();
    let status = parts.status;
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        // The body could not be read back. Returning the original status with an
        // empty body is worse than saying what happened.
        Err(_) => {
            return (
                status,
                Json(kaus_es::response::error(
                    status.as_u16(),
                    "internal_error",
                    "the error body could not be read",
                )),
            )
                .into_response()
        }
    };

    let (kind, reason) = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => {
            let e = v.get("error");
            let kind = e
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("illegal_argument_exception")
                .to_string();
            let reason = e
                .and_then(|e| e.get("message"))
                .or_else(|| e.and_then(|e| e.get("reason")))
                .and_then(Value::as_str)
                .unwrap_or_else(|| status.canonical_reason().unwrap_or("request failed"))
                .to_string();
            (es_error_type(&kind), reason)
        }
        // Not our envelope at all -- a body from somewhere else, or empty.
        Err(_) => (
            es_error_type(""),
            String::from_utf8_lossy(&bytes).trim().to_string(),
        ),
    };

    let reason = if reason.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_string()
    } else {
        reason
    };
    (
        status,
        Json(kaus_es::response::error(status.as_u16(), kind, &reason)),
    )
        .into_response()
}

/// Kaus's error names in Elasticsearch's vocabulary.
///
/// Clients branch on these. `index_not_found_exception` in particular is how a
/// client tells "this index has not been created yet", which it recovers from by
/// creating it, apart from "your request was wrong", which it must not retry.
fn es_error_type(kaus_type: &str) -> &'static str {
    match kaus_type {
        "index_not_found" => "index_not_found_exception",
        // A path that matched no handler at all. Deliberately not
        // `index_not_found_exception`: a client that sees that one creates the
        // index and tries again, which would turn a misspelt endpoint into a
        // silent loop.
        "not_found" => "resource_not_found_exception",
        "doc_not_found" => "document_missing_exception",
        "already_exists" => "resource_already_exists_exception",
        "version_conflict" => "version_conflict_engine_exception",
        "timeout" => "search_phase_execution_exception",
        "bad_request" | "schema" | "query" | "expr" => "illegal_argument_exception",
        // What Elasticsearch returns when `size` exceeds max_result_window,
        // which is the same refusal for the same reason. Spelled out rather
        // than left to the catch-all below, so that changing the catch-all
        // cannot quietly change this.
        "too_costly" => "illegal_argument_exception",
        // Elasticsearch's security plugin returns this for both "who are
        // you" and "not you"; the status code tells them apart.
        "unauthenticated" | "forbidden" => "security_exception",
        // What Elasticsearch says when it sheds load rather than queue it.
        "too_many_requests" => "es_rejected_execution_exception",
        "internal" | "storage" => "internal_error",
        _ => "illegal_argument_exception",
    }
}
