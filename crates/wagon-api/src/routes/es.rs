//! The Elasticsearch-compatible surface.
//!
//! These routes exist so that a client written for Elasticsearch -- a framework
//! integration, an official language client, whatever tooling is already in
//! place -- can be pointed at Wagon without being rewritten first. They are a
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
//! The second is that **nothing here is allowed to guess**. Where Wagon cannot
//! express what was asked, the request fails with a message naming the clause.
//! A compatibility layer that drops an unrecognised filter returns a plausible
//! page of the wrong documents, and the caller has no way to tell.

use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, Query as UrlQuery, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use wagon_core::{DocId, WagonError, WriteOp};

use super::es_rollover::{self, Conditions, Measured};
use super::es_templates;
use super::{blocking, relay, AppState};
use crate::error::{ApiError, ApiResult};
use crate::es_aliases::{self, AliasAction};

/// Wagon's own name for the document id when a schema does not say otherwise.
const DEFAULT_ID_FIELD: &str = "id";

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::from(WagonError::BadRequest(msg.into()))
}

/// The instant this request began, for resolving date math.
///
/// Read once per request so that `now` means the same millisecond in every
/// clause of it. Two bounds of one range that disagreed about when "now" was
/// would describe a window nobody asked for.
///
/// It also carries which of the index's fields are dates. An index that is
/// not here has none, and the search itself says that it is missing.
fn request_ctx(state: &AppState, index: &str) -> wagon_es::query::Ctx {
    match state.engine.schema_of(index) {
        Ok(schema) => wagon_es::query::Ctx::of(&schema),
        Err(_) => wagon_es::query::Ctx::default(),
    }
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
            shards.push(wagon_es::response::ShardHealth {
                available,
                missing: copies.len() - available,
                leader_available: copies.first().is_some_and(|n| up.get(n) == Some(&true)),
            });
        }
    }
    let nodes = up.values().filter(|ok| **ok).count();
    Ok(Json(wagon_es::response::cluster_health(
        "wagon", nodes, &shards,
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
/// The mapping is translated by `wagon_schema::opensearch`, which does not refuse
/// a mapping it cannot represent exactly: it takes the nearest thing it has, or
/// leaves the field out where it has nothing, and records each one. Every such
/// field comes back in the response under `wagon_notes`, naming the field, the
/// type asked for and what happened instead -- so a caller that reads the
/// response knows precisely which of its fields will not behave as it expects,
/// and the index is created rather than the migration stopping on a field
/// nobody searches.
///
/// A body that declares no `mappings` is where an index template comes in: the
/// caller has said which index it wants and nothing about what is in it, and a
/// template is somebody having already answered that question. A body that does
/// declare mappings is used as sent, because the request in front of us is more
/// specific than a pattern written weeks ago.
pub async fn put_index(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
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

    let from_template = raw.get("mappings").is_none();
    let applied = if from_template {
        state
            .templates
            .matching(&name)
            .map(|(_, body)| es_templates::apply(&name, &body))
            .transpose()?
    } else {
        None
    };

    // Searchkick and friends send `{"settings": ..., "mappings": {...}}`.
    let id_field = wagon_core::former_name::extension(&raw)
        .and_then(|k| k.get("id_field"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_ID_FIELD)
        .to_string();

    let template_aliases = applied
        .as_ref()
        .map(|a| a.aliases.clone())
        .unwrap_or_default();

    let (schema, notes) = match applied {
        Some(applied) => (applied.schema, applied.notes),
        None => {
            let translation = wagon_schema::opensearch::translate(&name, &id_field, &raw)
                .map_err(|e| bad(format!("cannot translate the mapping: {e}")))?;
            let notes: Vec<Value> = translation
        .unsupported
        .iter()
        .map(|u| json!({"field": u.field, "type": u.source_type, "dropped": true, "reason": u.reason}))
        .chain(translation.approximations.iter().map(|u| {
            json!({"field": u.field, "type": u.source_type, "dropped": false, "reason": u.reason})
        }))
        .collect();
            (translation.schema, notes)
        }
    };

    // Placement and routing are Wagon's own, not Elasticsearch's: a mapping
    // says how many shards an index has and never which machine holds them,
    // because there that is the cluster's business rather than the mapping's.
    // They live under `wagon` beside `id_field`, named so they cannot be
    // mistaken for something Elasticsearch defines -- and without them an
    // index created by an Elasticsearch client could not be spread across
    // nodes at all.
    let mut schema = schema;
    if let Some(ext) = wagon_core::former_name::extension(&raw) {
        if let Some(field) = ext.get("routing_field").and_then(Value::as_str) {
            if !schema.fields.iter().any(|f| f.name == field) {
                return Err(bad(format!(
                    "`{field}` is not a field of this index, so it cannot decide \
                     which shard a document lands on. Declare it in the mappings"
                )));
            }
            schema.routing_field = Some(field.to_string());
        }
        if let Some(nodes) = ext.get("shard_nodes") {
            schema.shard_nodes = Some(serde_json::from_value(nodes.clone()).map_err(|e| {
                bad(format!(
                    "`shard_nodes` is not a placement: {e}. Give one node per \
                     shard, or a list of copies per shard with the preferred \
                     primary first"
                ))
            })?);
        }
    }

    // Aliases given at creation time, which is how an index is born live.
    let mut alias_actions: Vec<AliasAction> = raw
        .get("aliases")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .map(|(alias, spec)| AliasAction::Add {
                    index: name.clone(),
                    alias: alias.clone(),
                    is_write_index: spec.get("is_write_index").and_then(Value::as_bool),
                })
                .collect()
        })
        .unwrap_or_default();
    // A template's aliases too, when the template is what described this
    // index. Without them a templated index is born outside the alias its
    // writers and its rollover both address it by. The body wins where both
    // name the same alias, for the same reason its mappings do.
    for (alias, write) in template_aliases {
        if !alias_actions
            .iter()
            .any(|a| matches!(a, AliasAction::Add { alias: existing, .. } if *existing == alias))
        {
            alias_actions.push(AliasAction::Add {
                index: name.clone(),
                alias,
                is_write_index: write.then_some(true),
            });
        }
    }

    // Through the shared path, so that an index created by an Elasticsearch
    // client reaches every node its placement names, exactly as one created
    // through `/v1/indices` does.
    let created = super::create_index_everywhere(&state, &headers, schema).await?;

    if !alias_actions.is_empty() {
        state.aliases.apply(&alias_actions)?;
    }

    let mut out = json!({
        "acknowledged": true,
        "shards_acknowledged": true,
        "index": name,
    });
    if !notes.is_empty() {
        // Named so it cannot be mistaken for something Elasticsearch returns.
        out["wagon_notes"] = Value::Array(notes);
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
        let writes = state.aliases.write_indices();
        let aliases: serde_json::Map<String, Value> = state
            .aliases
            .for_index(&index)
            .into_iter()
            .map(|a| {
                let is_write = writes.get(&a) == Some(&index);
                (a, alias_body(is_write))
            })
            .collect();
        out.insert(
            index.clone(),
            json!({
                "aliases": aliases,
                "mappings": mappings_of(&info.schema),
                "settings": settings_of(&index, &info.schema),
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
        // Asked for before a reindex, to copy the old index's settings onto
        // the new one -- so the shard count has to be the real one. It used to
        // be the literal "1", under a comment saying Wagon had no shards, and
        // it stayed that way after shards arrived: an index created through
        // `PUT /{index}` with `number_of_shards: 8` got its eight shards and
        // then reported one, so anyone checking their migration here would
        // conclude sharding had not worked.
        let engine = std::sync::Arc::clone(&state.engine);
        let target = index.clone();
        let info = blocking(move || engine.index_info(&target)).await?;
        out.insert(
            index.clone(),
            json!({"settings": settings_of(&index, &info.schema)}),
        );
    }
    if out.is_empty() {
        return Err(not_found(&name));
    }
    Ok(Json(Value::Object(out)))
}

fn settings_of(index: &str, schema: &wagon_core::IndexSchema) -> Value {
    json!({
        "index": {
            // A string, as Elasticsearch sends it: clients parse it either way,
            // and one of them compares it to "1".
            "number_of_shards": schema.shards.max(1).to_string(),
            // Replication in Wagon is `shard_nodes` or a shared log, not a
            // number, so there is no honest value here but zero.
            "number_of_replicas": "0",
            "provided_name": index,
        }
    })
}

/// Wagon's schema written back out as an Elasticsearch mapping.
///
/// This is read by clients deciding whether a field can be aggregated or sorted,
/// so the types have to reflect what Wagon will actually do, not what was
/// originally sent.
fn mappings_of(schema: &wagon_core::IndexSchema) -> Value {
    let mut props = serde_json::Map::new();
    for def in &schema.fields {
        props.insert(def.name.clone(), json!({"type": es_type(def)}));
    }
    json!({"properties": props})
}

fn es_type(def: &wagon_core::FieldDef) -> &'static str {
    use wagon_core::FieldType;
    match &def.ftype {
        FieldType::Text { .. } => "text",
        FieldType::Keyword { .. } => "keyword",
        FieldType::I64 => "long",
        FieldType::U64 => "unsigned_long",
        FieldType::F64 => "double",
        FieldType::Bool => "boolean",
        FieldType::Date => "date",
        FieldType::Json => "object",
        FieldType::DenseVector { .. } => "dense_vector",
    }
}

fn not_found(name: &str) -> ApiError {
    ApiError::from(WagonError::IndexNotFound(format!("no such index [{name}]")))
}

/// `GET /_alias`, `GET /_alias/{name}`, `GET /{index}/_alias`
pub async fn get_aliases(State(state): State<AppState>) -> Json<Value> {
    // Keyed by index, each with its aliases: the shape clients expect.
    let mut by_index: serde_json::Map<String, Value> = serde_json::Map::new();
    let writes = state.aliases.write_indices();
    for (alias, targets) in state.aliases.all() {
        for index in targets {
            let is_write = writes.get(&alias) == Some(&index);
            let entry = by_index
                .entry(index)
                .or_insert_with(|| json!({"aliases": {}}));
            entry["aliases"][&alias] = alias_body(is_write);
        }
    }
    Json(Value::Object(by_index))
}

/// What an alias looks like against one index.
///
/// `is_write_index` is reported only where it is true, which is what
/// Elasticsearch does: an alias over a single index has no write index and
/// saying `false` would suggest its writes go nowhere.
fn alias_body(is_write_index: bool) -> Value {
    if is_write_index {
        json!({"is_write_index": true})
    } else {
        json!({})
    }
}

/// `GET /_alias/{name}` -- only the indices that alias points at.
pub async fn get_alias(
    State(state): State<AppState>,
    Path(alias): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut out = serde_json::Map::new();
    let write = state.aliases.write_index(&alias);
    for index in state.aliases.all().get(&alias).cloned().unwrap_or_default() {
        let body = alias_body(write.as_deref() == Some(index.as_str()));
        out.insert(index, json!({"aliases": {alias.clone(): body}}));
    }
    if out.is_empty() {
        return Err(ApiError::from(WagonError::IndexNotFound(format!(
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

// --------------------------------------------------------- index templates ---

/// The Elasticsearch shape for one template: the name beside the body as sent.
fn template_entry(name: &str, body: &Value) -> Value {
    json!({"name": name, "index_template": body})
}

/// `PUT /_index_template/{name}`
pub async fn put_index_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    state.templates.put(&name, raw)?;
    Ok(Json(json!({"acknowledged": true})))
}

/// `GET /_index_template/{name}`
pub async fn get_index_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let body = state.templates.get(&name).ok_or_else(|| {
        ApiError::from(WagonError::IndexNotFound(format!(
            "no index template [{name}]"
        )))
    })?;
    Ok(Json(
        json!({"index_templates": [template_entry(&name, &body)]}),
    ))
}

/// `GET /_index_template`
pub async fn get_index_templates(State(state): State<AppState>) -> Json<Value> {
    let all: Vec<Value> = state
        .templates
        .all()
        .iter()
        .map(|(name, body)| template_entry(name, body))
        .collect();
    Json(json!({ "index_templates": all }))
}

/// `DELETE /_index_template/{name}`
pub async fn delete_index_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    if !state.templates.delete(&name)? {
        return Err(ApiError::from(WagonError::IndexNotFound(format!(
            "no index template [{name}]"
        ))));
    }
    Ok(Json(json!({"acknowledged": true})))
}

fn component_entry(name: &str, body: &Value) -> Value {
    json!({"name": name, "component_template": body})
}

fn no_component(name: &str) -> ApiError {
    ApiError::from(WagonError::IndexNotFound(format!(
        "no component template [{name}]"
    )))
}

/// `PUT /_component_template/{name}`
pub async fn put_component_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    state
        .templates
        .put_component(&name, serde_json::from_slice(&body)?)?;
    Ok(Json(json!({"acknowledged": true})))
}

/// `GET /_component_template/{name}`
pub async fn get_component_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let body = state
        .templates
        .component(&name)
        .ok_or_else(|| no_component(&name))?;
    Ok(Json(
        json!({"component_templates": [component_entry(&name, &body)]}),
    ))
}

/// `GET /_component_template`
pub async fn get_component_templates(State(state): State<AppState>) -> Json<Value> {
    let all: Vec<Value> = state
        .templates
        .components()
        .iter()
        .map(|(name, body)| component_entry(name, body))
        .collect();
    Json(json!({ "component_templates": all }))
}

/// `DELETE /_component_template/{name}`
pub async fn delete_component_template(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    if !state.templates.delete_component(&name)? {
        return Err(no_component(&name));
    }
    Ok(Json(json!({"acknowledged": true})))
}

/// Create `index` from the template that governs it, if it is not there yet.
///
/// Wagon does not create an index because something wrote to it: a schema
/// guessed from whichever document happened to arrive first is a hazard that
/// shows up months later, and a typo in an index name ought to be a loud
/// error. A template is what makes this case different. Somebody has written
/// down what an index of this name should be, so creating one is carrying out
/// an instruction rather than guessing, and the time-series indices this is
/// for are born at midnight when nobody is there to create them by hand.
///
/// An index no template matches is still not created, and the caller gets the
/// `index_not_found_exception` it would have got before.
pub(crate) async fn ensure_index(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    index: &str,
) -> ApiResult<bool> {
    // The template lookup comes first because it is a read of a map held in
    // memory, and asking the engine what exists is not. On a server with no
    // templates at all -- which is most of them -- this costs nothing.
    let Some((_, template)) = state.templates.matching(index) else {
        return Ok(false);
    };
    if exists(state, index).await? {
        return Ok(false);
    }
    let applied = es_templates::apply(index, &template)?;

    // Two writers racing here both create the same index from the same
    // template, and the second is told it already exists with an identical
    // schema, which is not an error and not a difference anyone can see.
    // Through the shared path, because a template may name a placement and
    // an index born on one node alone is the bug this avoids.
    super::create_index_everywhere(state, headers, applied.schema).await?;

    if !applied.aliases.is_empty() {
        let actions: Vec<AliasAction> = applied
            .aliases
            .into_iter()
            .map(|(alias, write)| AliasAction::Add {
                index: index.to_string(),
                alias,
                is_write_index: write.then_some(true),
            })
            .collect();
        state.aliases.apply(&actions)?;
    }
    Ok(true)
}

// ---------------------------------------------------------------- rollover ---

#[derive(Debug, Deserialize, Default)]
pub struct RolloverParams {
    #[serde(default)]
    pub dry_run: Option<String>,
}

/// `POST /{alias}/_rollover`
pub async fn rollover(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
    UrlQuery(params): UrlQuery<RolloverParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    rollover_inner(state, &headers, name, None, &params, body).await
}

/// `POST /{alias}/_rollover/{new_index}`
pub async fn rollover_to(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((name, new_index)): Path<(String, String)>,
    UrlQuery(params): UrlQuery<RolloverParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    rollover_inner(state, &headers, name, Some(new_index), &params, body).await
}

/// Move an alias's writes onto the next index, if the current one has had
/// enough.
///
/// The response says what was decided and why: both index names, whether it
/// rolled, and each condition's own answer. Tooling reads those results to
/// decide what to do next -- a retention job that only saw `rolled_over:
/// false` could not tell "not big enough yet" from "I could not measure it".
async fn rollover_inner(
    state: AppState,
    headers: &axum::http::HeaderMap,
    name: String,
    new_index: Option<String>,
    params: &RolloverParams,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    let conditions = Conditions::parse(&raw)?;
    let dry_run = matches!(params.dry_run.as_deref(), Some("") | Some("true"));

    if !state.aliases.is_alias(&name) {
        return Err(bad(format!(
            "`{name}` is not an alias, and a rollover moves an alias from the \
             index it writes to onto the next one. Point an alias at the index \
             first: POST /_aliases"
        )));
    }
    let old_index = state.aliases.resolve_one(&name)?;
    let new_index = match new_index {
        Some(n) if n.starts_with('_') => return Err(bad(format!("`{n}` is not an index name"))),
        Some(n) => n,
        None => es_rollover::next_index_name(&old_index)?,
    };
    if new_index == old_index {
        return Err(bad(format!(
            "`{new_index}` is the index `{name}` already writes to, so rolling \
             onto it would do nothing"
        )));
    }

    let engine = state.engine.clone();
    let target = old_index.clone();
    let info = blocking(move || engine.index_info(&target)).await?;
    let docs = info.stats.num_docs;

    let data_dir = state.engine.data_dir().map(|p| p.to_path_buf());
    let measured = {
        let index = old_index.clone();
        blocking(move || {
            Ok(Measured {
                docs,
                age_ms: es_rollover::index_age_ms(data_dir.as_deref(), &index),
                size_bytes: es_rollover::index_bytes(data_dir.as_deref(), &index),
            })
        })
        .await?
    };

    let results = conditions.evaluate(&measured);
    let rolled_over = conditions.met(&measured) && !dry_run;

    if rolled_over {
        // A template governing the new name describes it better than the
        // index being left behind does: it is the current answer to "what
        // should an index called this be", and rolling over is exactly when
        // a changed template is meant to take effect. Without one, the next
        // index is the current one's schema under a new name, because a
        // series whose fields change halfway is not a series.
        let (schema, aliases) = match state.templates.matching(&new_index) {
            Some((_, template)) => {
                let applied = es_templates::apply(&new_index, &template)?;
                (applied.schema, applied.aliases)
            }
            None => {
                let mut schema = info.schema.clone();
                schema.name = new_index.clone();
                (schema, Vec::new())
            }
        };
        // The next index of a series lands on the same machines as the one
        // before it, so this goes through the shared path like every other
        // create.
        super::create_index_everywhere(&state, headers, schema).await?;

        // One action list, so no search and no write can land between the new
        // index joining the alias and the writes moving onto it.
        let mut actions = vec![AliasAction::add_write(new_index.clone(), name.clone())];
        for (alias, write) in aliases {
            if alias != name {
                actions.push(AliasAction::Add {
                    index: new_index.clone(),
                    alias,
                    is_write_index: write.then_some(true),
                });
            }
        }
        state.aliases.apply(&actions)?;
    }

    let conditions: serde_json::Map<String, Value> = results
        .into_iter()
        .map(|(label, met)| (label, Value::Bool(met)))
        .collect();
    Ok(Json(json!({
        "acknowledged": rolled_over,
        "shards_acknowledged": rolled_over,
        "old_index": old_index,
        "new_index": new_index,
        "rolled_over": rolled_over,
        "dry_run": dry_run,
        "conditions": conditions,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct RefreshParams {
    #[serde(default)]
    pub refresh: Option<String>,
    /// Optimistic concurrency, Elasticsearch's spelling. See [`precondition`].
    #[serde(default)]
    pub if_seq_no: Option<u64>,
    #[serde(default)]
    pub if_primary_term: Option<u64>,
    /// External versioning. Not supported, and refused rather than ignored:
    /// a client that drives versions from a source database is using them to
    /// decide which of two writes wins, and silently dropping that makes the
    /// last writer win instead -- which is the thing it was avoiding.
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(default)]
    pub version_type: Option<String>,
    /// `create` asks for what `_create` does. Passed over, it replaced the
    /// document it was there to protect.
    #[serde(default)]
    pub op_type: Option<String>,
    #[serde(default)]
    pub pipeline: Option<String>,
}

impl RefreshParams {
    fn creates(&self) -> ApiResult<bool> {
        match self.op_type.as_deref() {
            None | Some("index") => Ok(false),
            Some("create") => Ok(true),
            Some(other) => Err(bad(format!(
                "`op_type` is `index` or `create`, not `{other}`"
            ))),
        }
    }

    fn refresh(&self) -> ApiResult<super::Refresh> {
        super::Refresh::parse(self.refresh.as_deref())
    }

    /// The write preconditions this request carries, after refusing the ones
    /// this server cannot honour.
    fn precondition(&self, id: &str) -> ApiResult<Option<u64>> {
        self.no_external_versioning()?;
        precondition(id, self.if_seq_no, self.if_primary_term)
    }

    fn no_external_versioning(&self) -> ApiResult<()> {
        if self.version.is_some() || self.version_type.is_some() {
            return Err(bad(wagon_es::bulk::unsupported("version")));
        }
        if self.pipeline.as_deref().is_some_and(|p| p != "_none") {
            return Err(bad(wagon_es::bulk::unsupported("pipeline")));
        }
        Ok(())
    }
}

/// `POST /{index}/_refresh`
pub async fn refresh(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut failed = 0;
    for index in state.aliases.resolve(&name) {
        let engine = state.engine.clone();
        let target = index.clone();
        blocking(move || engine.refresh(&target)).await?;
        failed += relay::refresh_peers(&state, &headers, &index).await?.len();
    }
    Ok(Json(json!({
        "_shards": {"total": 1 + failed, "successful": 1, "failed": failed}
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
    Ok(Json(
        search_one(&state, &headers, name, raw, &params).await?,
    ))
}

/// One search, from a parsed body: what `POST /{index}/_search` does, and
/// what each line of an `_msearch` does. Shared so the two cannot drift --
/// a multi-search whose scoring, limits or forwarding differed from the
/// single search it stands in for would be worse than not having one.
async fn search_one(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    name: String,
    raw: Value,
    params: &std::collections::HashMap<String, String>,
) -> ApiResult<Value> {
    let index = state.aliases.resolve_one(&name)?;
    // A top-level key Wagon does not read is not refused -- that would refuse
    // every body carrying a field Wagon has not implemented yet -- but it is
    // not passed over in silence either. `{"quary": ...}` is a typo that
    // turns a filtered search into a match_all over the whole index, and
    // without this the caller sees results and no reason to doubt them.
    let mut ignored = wagon_es::search::unknown_search_keys(&raw);
    // And the same one level down, inside the aggregations, where a typo in
    // `size` returns every bucket instead of one and a typo in a range bound
    // widens the bucket rather than emptying it. Both look like results.
    if let Some(aggs) = raw.get("aggs").or_else(|| raw.get("aggregations")) {
        ignored.extend(
            wagon_es::search::unknown_agg_keys(aggs)
                .into_iter()
                .map(|path| format!("aggs.{path}")),
        );
    }
    ignored.extend(wagon_es::search::named_clauses(&raw));
    let suggesters = match raw.get("suggest") {
        None | Some(Value::Null) => None,
        Some(s) => {
            let (specs, unread) = wagon_es::suggest::translate(s)?;
            ignored.extend(unread);
            Some(specs)
        }
    };
    let mut req = wagon_es::search::translate_search_at(&index, &raw, &request_ctx(state, &index))?;
    // The query-string spellings, which Elasticsearch accepts alongside the
    // `_source` object in the body. Ignored here until 1.6.5, so a caller who
    // excluded a field on the URL was handed it regardless.
    req.source.extend(source_param(params, "_source_includes"));
    req.source_exclude
        .extend(source_param(params, "_source_excludes"));
    if req.timeout_ms.is_none() {
        req.timeout_ms = Some(state.default_timeout_ms);
    }
    // Elasticsearch always reports a total; Wagon only counts past the window
    // when asked, so a client reading `hits.total.value` gets the real number.
    req.track_total_hits = true;
    // `?routing=` sends the search to the one shard that can hold the
    // matching documents, as it does in Elasticsearch. On an unsharded index
    // it means nothing and is ignored, which is also what happens there.
    req.routing = params.get("routing").cloned();
    // The URL spellings of the three things that decide which documents come
    // back. All three were ignored: `?size=100` returned ten, `?from=` never
    // paged, and `?sort=` left the order to scoring -- each of them a wrong
    // answer to an ordinary request, delivered with HTTP 200.
    //
    // The body wins where it set the value, because it is the more specific
    // of the two and Elasticsearch resolves it the same way.
    apply_url_search_params(&mut req, &raw, params)?;
    // OpenSearch works out no score for a search in another order, and says so.
    let sorted = !req.sort.is_empty() && raw.get("track_scores") != Some(&json!(true));
    let scored = !sorted || req.sort.iter().any(|k| k.field == "_score");
    if !req.search_after.is_empty() && req.sort.is_empty() {
        return Err(bad(
            "`search_after` needs a `sort`: its values are the last hit's sort values",
        ));
    }
    // Sort keys that name the document rather than a field of it. `_id` is a
    // declared field here, under whatever name the index gave it. `_doc` asks
    // for whatever order is cheapest, and `_shard_doc` for a tie-break; the id
    // is a stable answer to both. The `scan` helper of every client sends
    // `_doc`, so refusing it refused every export written with one.
    let by_document = |k: &wagon_core::SortKey| ["_id", "_doc", "_shard_doc"].contains(&&*k.field);
    if req.sort.iter().any(by_document) {
        let schema = state.engine.schema_of(&index)?;
        let id_field = schema.id_field.clone();
        // An id that cannot be sorted on is an error when it was asked for by
        // name, and no reason to refuse a caller who did not mind the order.
        if !schema.field(&id_field).is_some_and(|f| f.fast) {
            req.sort.retain(|k| k.field == "_id" || !by_document(k));
        }
        for key in req.sort.iter_mut().filter(|k| by_document(k)) {
            key.field.clone_from(&id_field);
        }
    }
    ignored.extend(unknown_url_params(params));

    let engine = state.engine.clone();
    let started = Instant::now();
    let deadline = req
        .timeout_ms
        .map(|ms| started + std::time::Duration::from_millis(ms));
    // `?scroll=1m` asks for a walk over the whole result set that keeps seeing
    // the index as it was now, rather than a single page of it.
    state.limits.check(&req)?;
    if let Some(ttl) = params.get("scroll") {
        if suggesters.is_some() {
            return Err(bad(
                "a scroll cannot carry `suggest`: every page would repeat it. Ask for the \
                 suggestions in a search of their own",
            ));
        }
        let ttl = scroll_ttl_ms(ttl)?;
        let (req, aggs) = req.split_post_filter();
        if aggs.is_some() {
            return Err(bad(
                "a scroll cannot carry both `post_filter` and aggregations: they are two \
                 searches, and a scroll holds one. Ask for the aggregations in a search of \
                 their own",
            ));
        }
        let (resp, id) = blocking(move || engine.scroll_start(&req, ttl, deadline)).await?;
        let mut out = wagon_es::response::search(&name, &resp);
        wagon_es::response::metric_values(&mut out, &raw);
        with_scroll_id(&mut out, &id);
        note_ignored_keys(&mut out, &ignored);
        return Ok(out);
    }
    // Across nodes by the same path the native route takes. Going straight
    // to the local engine here meant an Elasticsearch client searching a
    // distributed index without a routing key was refused, while the same
    // search through `/v1` was answered -- so Wagon was a drop-in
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
    let authorization = crate::forward::Peers::authorization(headers);
    let forwarded_by = crate::forward::Peers::already_forwarded(headers);
    if wagon_es::suggest::suggest_only(&raw) {
        req.query = wagon_core::Query::MatchNone;
    }
    let resp = crate::routes::read::run_search_from(state, req, forwarded_by, authorization, opts)
        .await?
        .0;
    let mut out = wagon_es::response::search(&name, &resp);
    wagon_es::response::metric_values(&mut out, &raw);
    if sorted {
        out["hits"]["max_score"] = Value::Null;
    }
    if let (false, Some(hits)) = (scored, out["hits"]["hits"].as_array_mut()) {
        for hit in hits {
            hit["_score"] = Value::Null;
        }
    }
    if let Some(specs) = suggesters {
        let found = crate::routes::read::run_suggest(state, &index, &specs, headers).await?;
        out["suggest"] = wagon_es::suggest::render(&specs, &found);
    }
    note_ignored_keys(&mut out, &ignored);
    Ok(out)
}

/// Report top-level search keys Wagon did not read, under `wagon_notes`.
///
/// The same shape `PUT /{index}` uses for a mapping field it could not
/// represent: the request is answered, and the caller is told exactly which
/// part of what it sent had no effect.
/// The query-string parameters a search reads.
///
/// Anything outside this list is reported in `wagon_notes` rather than passed
/// over, for the reason the body already had the same check: a parameter the
/// server does not read is a filter, a page size or a sort order that the
/// caller believes is in force, and the results look ordinary without it.
const SEARCH_URL_PARAMS: &[&str] = &[
    "routing",
    "scroll",
    "search_type",
    "_source_includes",
    "_source_excludes",
    "size",
    "from",
    "sort",
    // Read and deliberately answered exactly: Wagon always counts, so asking
    // it to count is not a change and asking it not to only costs time.
    "track_total_hits",
    // An early-termination hint. Ignoring it returns the complete answer
    // rather than a truncated one, so it cannot make a result wrong.
    "terminate_after",
    // Nothing here is distributed across nodes, so there is no replica to
    // prefer and no timing to report differently.
    "preference",
    "ignore_unavailable",
    "allow_no_indices",
    "expand_wildcards",
    // `_msearch` shares this path and carries its own parameters on the
    // URL. These are concurrency and transport hints: like `preference`
    // above, none of them can change which documents an answer contains,
    // so reporting them would be a false alarm against the one check that
    // exists to catch real ones.
    "max_concurrent_searches",
    "max_concurrent_shard_requests",
    "ccs_minimize_roundtrips",
    "typed_keys",
    "rest_total_hits_as_int",
    "pretty",
    "human",
    "error_trace",
    "filter_path",
];

fn unknown_url_params(params: &std::collections::HashMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = params
        .keys()
        .filter(|k| !SEARCH_URL_PARAMS.contains(&k.as_str()))
        .map(|k| format!("?{k}"))
        .collect();
    // A HashMap has no order and a response that changes between identical
    // requests is its own small bug.
    out.sort();
    out
}

/// `?size=`, `?from=` and `?sort=`, which Elasticsearch takes on the URL as
/// well as in the body.
fn apply_url_search_params(
    req: &mut wagon_core::search::SearchRequest,
    raw: &Value,
    params: &std::collections::HashMap<String, String>,
) -> ApiResult<()> {
    // A URI search. Wagon has no Lucene query-string parser -- `query_string`
    // in the body is refused by name for the same reason -- and the answer
    // to an unparsed `?q=` was every document in the index, which is the one
    // answer a caller filtering with `q` must never be handed.
    reject_uri_query(params)?;

    if let Some(raw_size) = params.get("size") {
        if raw.get("size").is_none() {
            req.size = raw_size
                .parse()
                .map_err(|_| bad(format!("`?size={raw_size}` is not a whole number")))?;
        }
    }
    if let Some(raw_from) = params.get("from") {
        if raw.get("from").is_none() {
            req.from = raw_from
                .parse()
                .map_err(|_| bad(format!("`?from={raw_from}` is not a whole number")))?;
        }
    }
    if let Some(raw_sort) = params.get("sort") {
        if raw.get("sort").is_none() {
            req.sort = parse_url_sort(raw_sort)?;
        }
    }
    Ok(())
}

/// `?q=`, the URI search.
///
/// Wagon has no Lucene query-string parser -- `query_string` in the body is
/// refused by name for the same reason -- and the answer to an unparsed
/// `?q=` was every document in the index on `_search` and every document
/// counted on `_count`. That is the one answer a caller narrowing a request
/// must never be handed, so it is a refusal rather than a default.
fn reject_uri_query(params: &std::collections::HashMap<String, String>) -> ApiResult<()> {
    match params.get("q") {
        Some(q) => Err(bad(format!(
            "`?q={q}` is a Lucene query string, which Wagon does not parse. \
             Send the query in the body instead, as `{{\"query\": {{...}}}}`"
        ))),
        None => Ok(()),
    }
}

/// Elasticsearch's URL sort: `field`, `field:asc`, `field:desc`, comma-joined.
fn parse_url_sort(raw: &str) -> ApiResult<Vec<wagon_core::search::SortKey>> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|clause| {
            let (field, desc) = match clause.split_once(':') {
                Some((f, "asc")) => (f, false),
                Some((f, "desc")) => (f, true),
                Some((_, other)) => {
                    return Err(bad(format!(
                        "`?sort=` takes `field`, `field:asc` or `field:desc`; \
                         `{other}` is neither a direction nor a field"
                    )))
                }
                None => (clause, false),
            };
            Ok(wagon_core::search::SortKey {
                field: field.to_string(),
                desc,
                expr: None,
                missing_last: true,
            })
        })
        .collect()
}

fn note_ignored_keys(out: &mut Value, ignored: &[String]) {
    if ignored.is_empty() {
        return;
    }
    let notes: Vec<Value> = ignored
        .iter()
        .map(|k| {
            json!({
                "key": k,
                "ignored": true,
                "reason": match k.strip_prefix('?') {
                    Some(p) => format!(
                        "Wagon does not read `{p}` as a query-string parameter; it had no effect"
                    ),
                    None => format!("Wagon does not read `{k}` in a search body; it had no effect"),
                },

            })
        })
        .collect();
    out["wagon_notes"] = Value::Array(notes);
}

/// `POST /_msearch` and `POST /{index}/_msearch` -- several searches in one
/// request body.
///
/// The body is NDJSON in pairs: a header line naming the index, then the
/// search itself.
///
/// ```text
/// {"index": "posters"}
/// {"query": {"match": {"title": "road"}}, "size": 3}
/// {"index": "circles"}
/// {"query": {"match_all": {}}}
/// ```
///
/// **A search that fails does not fail the request.** Its slot in
/// `responses` holds that error and its status, and the rest still answer,
/// which is the whole reason a client batches: one bad index name should not
/// cost it the other nine answers. The response is 200 even when every one
/// of them failed, matching Elasticsearch.
///
/// The searches run one after another rather than at once. Elasticsearch
/// runs them concurrently; here the saving is the round trips, not the
/// server-side parallelism, and a batch that could start an unbounded number
/// of concurrent searches is a way to drive one node's load from one
/// request.
pub async fn msearch(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    msearch_inner(state, headers, caller.map(|c| c.0), None, params, body).await
}

/// `POST /{index}/_msearch` -- header lines may leave the index to the path.
pub async fn msearch_for_index(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(index): Path<String>,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    msearch_inner(
        state,
        headers,
        caller.map(|c| c.0),
        Some(index),
        params,
        body,
    )
    .await
}

async fn msearch_inner(
    state: AppState,
    headers: axum::http::HeaderMap,
    caller: Option<crate::guard::Caller>,
    path_index: Option<String>,
    params: std::collections::HashMap<String, String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let text = std::str::from_utf8(&body)
        .map_err(|_| bad("an _msearch body must be UTF-8 NDJSON".to_string()))?;

    // Pair the lines up first, so a body that is malformed as a whole is
    // refused as a whole. Only a search that fails on its own terms gets an
    // error slot; "your request is not NDJSON" is not one of those.
    let mut pairs: Vec<(Value, Value)> = Vec::new();
    let mut header: Option<Value> = None;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: Value =
            serde_json::from_str(line).map_err(|e| bad(format!("_msearch line {}: {e}", n + 1)))?;
        match header.take() {
            None => header = Some(v),
            Some(h) => pairs.push((h, v)),
        }
    }
    if header.is_some() {
        return Err(bad(
            "_msearch ended on a header with no search after it; the body is pairs of lines, one naming the index and one holding the search"
                .to_string(),
        ));
    }

    let mut responses = Vec::with_capacity(pairs.len());
    for (head, search) in pairs {
        let index = match head.get("index") {
            Some(Value::String(s)) => Some(s.clone()),
            // `{"index": ["a", "b"]}` is Elasticsearch asking for one search
            // over several indices, which Wagon does not do -- the same
            // refusal `/_search` gives, in the slot it belongs to.
            Some(Value::Array(_)) => {
                responses.push(wagon_es::response::error(
                    400,
                    "illegal_argument_exception",
                    "Wagon searches one index at a time, so a list of indices in \
                     an _msearch header is not supported. Give one index per \
                     header line.",
                ));
                continue;
            }
            _ => None,
        };
        let name = match index.or_else(|| path_index.clone()) {
            Some(n) => n,
            None => {
                responses.push(wagon_es::response::error(
                    400,
                    "illegal_argument_exception",
                    "this _msearch header names no index, and the request was not \
                     sent to /{index}/_msearch",
                ));
                continue;
            }
        };
        // The guard checked the path, not this header's index.
        if let Err(e) = authorize_index(
            &state,
            caller.as_ref(),
            wagon_auth::Action::Read(name.clone()),
        ) {
            let kind = es_error_type(crate::error::error_type(&e.0));
            responses.push(wagon_es::response::error(
                e.status().as_u16(),
                kind,
                &e.0.to_string(),
            ));
            continue;
        }
        match search_one(&state, &headers, name, search, &params).await {
            Ok(mut out) => {
                if let Some(o) = out.as_object_mut() {
                    o.insert("status".into(), json!(200));
                }
                responses.push(out);
            }
            Err(e) => {
                // The same envelope every other Elasticsearch route gives,
                // carrying `type` and `reason` -- the two fields the Ruby
                // client and Searchkick read to tell one kind of failure from
                // another. The native error body spells it `message`, so
                // building this slot by hand made _msearch the one route
                // whose errors a client could not interpret.
                let status = e.status().as_u16();
                let kind = es_error_type(crate::error::error_type(&e.0));
                responses.push(wagon_es::response::error(status, kind, &e.0.to_string()));
            }
        }
    }

    Ok(Json(json!({ "responses": responses })))
}

/// `POST /_reindex` -- copy every document matching a query from one index
/// into another.
///
/// ```json
/// {"source": {"index": "old"}, "dest": {"index": "new"}}
/// ```
///
/// This is the synchronous, single-source form, which is what the API is
/// overwhelmingly used for: standing up a new mapping beside the old one and
/// filling it, or taking a copy before a migration. The parts that are not
/// here are refused by name rather than ignored, because a reindex that
/// silently dropped its `script` would produce a copy that looks right and
/// is not.
///
/// It reads through a scroll, so the copy is of the index as it was when the
/// reindex began. Writes arriving at the source afterwards are not in it --
/// the same point-in-time guarantee Elasticsearch gives, and the same
/// consequence: this is a copy, not a sync.
pub async fn reindex(
    State(state): State<AppState>,
    // Not read: a reindex is one node's own copy from its own engine, so
    // there is nothing to forward and no peer header to carry.
    _headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = serde_json::from_slice(&body)
        .map_err(|e| bad(format!("the _reindex body is not JSON: {e}")))?;
    let caller = caller.map(|c| c.0);

    let obj = raw
        .as_object()
        .ok_or_else(|| bad("an _reindex body is an object with `source` and `dest`"))?;

    // Refuse what is not implemented, by name. A reindex is used to move data
    // somewhere it will be trusted; one that quietly ignored half its
    // instructions would be the worst kind of wrong.
    for (key, why) in [
        (
            "script",
            "Wagon does not transform documents on the way through. \
                    Read, change and write them, or reindex and then update.",
        ),
        (
            "conflicts",
            "every document is written as a full replacement, so \
                       there is nothing to conflict with.",
        ),
        (
            "max_docs",
            "not implemented; narrow `source.query` instead.",
        ),
    ] {
        if obj.contains_key(key) {
            return Err(bad(format!("`_reindex` does not support `{key}`: {why}")));
        }
    }

    let source = obj
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("`_reindex` needs a `source` object"))?;
    let dest = obj
        .get("dest")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("`_reindex` needs a `dest` object"))?;

    if source.contains_key("remote") {
        return Err(bad(
            "`_reindex` cannot read from a remote cluster. Run it where the \
             source lives and write to this one, or copy the documents through \
             a client.",
        ));
    }
    for key in ["op_type", "version_type", "pipeline", "routing"] {
        if dest.contains_key(key) {
            return Err(bad(format!(
                "`_reindex` does not support `dest.{key}`; every document is \
                 written as a full replacement under its own id"
            )));
        }
    }

    // `source._source` and `source.slice` choose what is copied, and `size` is
    // the old name of `max_docs`.
    refuse_unread_keys("_reindex", obj, &["source", "dest"])?;
    refuse_unread_keys("_reindex.source", source, &["index", "query", "size"])?;
    refuse_unread_keys("_reindex.dest", dest, &["index"])?;

    let one_index = |o: &serde_json::Map<String, Value>, which: &str| -> ApiResult<String> {
        match o.get("index") {
            Some(Value::String(s)) => Ok(s.clone()),
            // Wagon searches one index at a time, so a list of sources would
            // have to be several reindexes. Saying so beats copying the first.
            Some(Value::Array(_)) => Err(bad(format!(
                "`_reindex` takes one `{which}.index`; run it once per index"
            ))),
            _ => Err(bad(format!("`_reindex` needs `{which}.index`"))),
        }
    };
    let from = state.aliases.resolve_one(&one_index(source, "source")?)?;
    let into = state.aliases.resolve_one(&one_index(dest, "dest")?)?;
    if from == into {
        return Err(bad(format!("`_reindex` would copy {from} onto itself")));
    }

    // Both indices are named in the body, so the guard has checked neither.
    // Reading the source matters as much as writing the destination: a
    // caller who may write anywhere but not read `secrets` could otherwise
    // copy it somewhere they can read.
    authorize_index(
        &state,
        caller.as_ref(),
        wagon_auth::Action::Read(from.clone()),
    )?;
    authorize_index(
        &state,
        caller.as_ref(),
        wagon_auth::Action::Write(into.clone()),
    )?;

    check_by_query_params("_reindex", &params)?;

    // Built through the ordinary search translation rather than by hand, so
    // a query here means exactly what the same query means in a search.
    let search_body = json!({
        "query": source.get("query").cloned().unwrap_or_else(|| json!({"match_all": {}})),
        "size": REINDEX_BATCH,
    });
    let started = Instant::now();
    let mut req =
        wagon_es::search::translate_search_at(&from, &search_body, &request_ctx(&state, &from))?;
    req.timeout_ms = Some(state.default_timeout_ms);
    req.track_total_hits = true;
    state.limits.check(&req)?;

    let engine = state.engine.clone();
    // The id does not change between pages: `scroll_next` hands back the
    // index it is walking, not a fresh id, so carrying its second value
    // forward asks the next page for a scroll named after the index.
    let (mut page, scroll) = {
        let e = engine.clone();
        let r = req.clone();
        blocking(move || e.scroll_start(&r, REINDEX_SCROLL_TTL_MS, None)).await?
    };

    let mut created = 0u64;
    let mut failures: Vec<Value> = Vec::new();
    loop {
        if page.hits.is_empty() {
            break;
        }
        let ops: Vec<wagon_core::WriteOp> = page
            .hits
            .iter()
            .map(|h| wagon_core::WriteOp::Index {
                doc: wagon_core::doc::Document {
                    id: h.id.clone(),
                    fields: h.source.clone().unwrap_or_default(),
                },
                if_version: None,
            })
            .collect();
        let ids: Vec<wagon_core::DocId> = page.hits.iter().map(|h| h.id.clone()).collect();

        let e = engine.clone();
        let target = into.clone();
        let results = blocking(move || Ok(e.apply_batch(&target, ops))).await?;
        for (id, r) in ids.into_iter().zip(results) {
            match r {
                Ok(_) => created += 1,
                // One document that will not go does not stop the copy, but
                // it is named: a reindex reporting success over a document it
                // lost is how a migration loses data quietly.
                Err(e) => failures.push(json!({
                    "index": into,
                    "id": id,
                    "cause": {"type": "write_failure", "reason": e.to_string()},
                    "status": 500,
                })),
            }
        }

        let e = engine.clone();
        let id = scroll.clone();
        let (next, _walking) =
            blocking(move || e.scroll_next(&id, REINDEX_SCROLL_TTL_MS, None)).await?;
        page = next;
    }

    let e = engine.clone();
    let id = scroll.clone();
    let _ = blocking(move || e.scroll_clear(&id)).await;

    if wants_refresh(&params) {
        let e = engine.clone();
        let target = into.clone();
        blocking(move || e.refresh(&target)).await?;
    }

    Ok(Json(json!({
        "took": started.elapsed().as_millis() as u64,
        "timed_out": false,
        "total": created + failures.len() as u64,
        "created": created,
        "updated": 0,
        "deleted": 0,
        "batches": 0,
        "version_conflicts": 0,
        "noops": 0,
        "retries": {"bulk": 0, "search": 0},
        "throttled_millis": 0,
        "requests_per_second": -1.0,
        "throttled_until_millis": 0,
        "failures": failures,
    })))
}

/// Documents read and written per round of a reindex. Big enough that the
/// copy is not dominated by round trips, small enough that one batch is not
/// the whole index in memory.
const REINDEX_BATCH: usize = 1_000;

/// Long enough that a slow batch does not lose the point in time, short
/// enough that an abandoned reindex stops pinning index files.
const REINDEX_SCROLL_TTL_MS: u64 = 300_000;

/// How long a scroll is held when the caller does not say.
const DEFAULT_SCROLL_TTL_MS: u64 = 60_000;

/// The longest a scroll is held, whatever was asked for. A scroll pins the
/// index files it started with, so an unbounded one leaks disk until restart.
const MAX_SCROLL_TTL_MS: u64 = 24 * 3_600_000;

fn scroll_ttl_ms(raw: &str) -> Result<u64, ApiError> {
    let ms = wagon_es::search::parse_duration_ms(raw)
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
    let mut out = wagon_es::response::search(&index, &resp);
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

/// Refuse a key of `body` that `route` does not read.
///
/// `_search` answers and adds a note, because its answer can be looked at. A
/// number, a deletion and a copy cannot: by the time anybody reads a note the
/// documents are gone.
fn refuse_unread_keys(
    route: &str,
    body: &serde_json::Map<String, Value>,
    known: &[&str],
) -> ApiResult<()> {
    for (key, value) in body {
        if !known.contains(&key.as_str()) && !value.is_null() {
            return Err(bad(format!(
                "`{route}` does not read `{key}`; it reads {}",
                known
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(())
}

/// Parameters of `_delete_by_query` and `_reindex` that can be left unread:
/// how fast to go, how to wait and how to print. None of them decides which
/// documents are touched.
const BY_QUERY_URL_PARAMS: &[&str] = &[
    "refresh",
    "wait_for_completion",
    "conflicts",
    "slices",
    "scroll",
    "scroll_size",
    "search_timeout",
    "search_type",
    "timeout",
    "requests_per_second",
    "wait_for_active_shards",
    "request_cache",
    "require_alias",
    "stats",
    "preference",
    "ignore_unavailable",
    "allow_no_indices",
    "expand_wildcards",
    "pretty",
    "human",
    "error_trace",
    "filter_path",
];

/// Refuse a query-string parameter that would have limited what is touched, or
/// that asks for a task to follow.
fn check_by_query_params(
    route: &str,
    params: &std::collections::HashMap<String, String>,
) -> ApiResult<()> {
    if params.get("wait_for_completion").map(String::as_str) == Some("false") {
        return Err(bad(format!(
            "`wait_for_completion=false` needs a task to report progress \
             against, and Wagon has no task API. `{route}` runs to completion \
             on this request.",
        )));
    }
    let mut unread: Vec<&String> = params
        .keys()
        .filter(|k| !BY_QUERY_URL_PARAMS.contains(&k.as_str()))
        .collect();
    unread.sort();
    match unread.first() {
        Some(key) => Err(bad(format!(
            "`{route}` does not read `?{key}=`, and going ahead without it could \
             touch more documents than you asked for. Narrow the query instead"
        ))),
        None => Ok(()),
    }
}

/// `?refresh` and `?refresh=true`.
fn wants_refresh(params: &std::collections::HashMap<String, String>) -> bool {
    matches!(params.get("refresh").map(String::as_str), Some("" | "true"))
}

/// `POST /{index}/_count`
pub async fn count(
    State(state): State<AppState>,
    Path(name): Path<String>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)?
    };
    // The same check `_search` makes, and for the same reason: `Value::get`
    // answers None on anything that is not an object, so a body wrapped in
    // brackets loses its `query` silently and this counts the whole index.
    // A count that is quietly wrong is worse than a 400.
    if !raw.is_object() {
        return Err(wagon_core::WagonError::Query(
            "a count body must be an object. A body wrapped in `[` and `]` is the usual cause; send the object itself".to_string(),
        )
        .into());
    }
    // `?q=` counted the whole index. A count is read as an answer -- is this
    // empty, how many will I have to page through, did the migration land --
    // so a filter that was dropped does not look like a dropped filter, it
    // looks like a number.
    reject_uri_query(&params)?;
    if let Some(body) = raw.as_object() {
        refuse_unread_keys("_count", body, &["query"])?;
    }
    let index = state.aliases.resolve_one(&name)?;
    let query = match raw.get("query") {
        Some(q) => wagon_es::query::translate_query_at(q, &request_ctx(&state, &index))?,
        None => wagon_core::Query::MatchAll,
    };

    let total = crate::routes::read::run_count(&state, &index, query, &headers).await?;
    let mut out = json!({
        "count": total,
        "_shards": {"total": 1, "successful": 1, "skipped": 0, "failed": 0}
    });
    // The same report `_search` makes. A count is a number a caller acts on
    // -- whether anything matched, how much there is to page through -- so a
    // parameter that was meant to narrow it and did not is worth saying out
    // loud rather than leaving in the difference between two numbers.
    note_ignored_keys(&mut out, &unknown_url_params(&params));
    Ok(Json(out))
}

/// `POST /_bulk` -- every action must name its own index.
pub async fn bulk(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    bulk_inner(state, &headers, caller.map(|c| c.0), None, params, body).await
}

/// `POST /{index}/_bulk` -- actions may leave the index to the path.
pub async fn bulk_for_index(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(index): Path<String>,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    bulk_inner(
        state,
        &headers,
        caller.map(|c| c.0),
        Some(index),
        params,
        body,
    )
    .await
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
    headers: &axum::http::HeaderMap,
    caller: Option<&crate::guard::Caller>,
    default_index: &Option<String>,
    ops: &[wagon_es::bulk::BulkOp],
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
        // Declaring a field changes an index and rebuilds it, so it needs
        // the same grant the write does. Skipped rather than refused: the
        // write loop gives this line its own 403, and a caller who may not
        // touch the index should not learn from this pass whether a field
        // was missing from it.
        if authorize_index(state, caller, wagon_auth::Action::Write(target.clone())).is_err() {
            continue;
        }
        if let Some(obj) = op.doc.as_ref().and_then(|d| d.as_object()) {
            by_index.entry(target).or_default().push(obj);
        }
    }

    for (index, docs) in by_index {
        let engine = state.engine.clone();
        let target = index.clone();
        // The schema alone, not `index_info`: that reports what the index
        // holds, which means reading every shard, which a node holding
        // some of them cannot do. Writing does not need the statistics,
        // and asking for them was why a write through this surface was
        // refused on an index spread across machines.
        let mut found = blocking(move || engine.schema_of(&target)).await.ok();
        // A templated index is created here rather than once per document,
        // for the same reason the fields are declared here: the batch that
        // creates an index is usually the batch that fills it, and creating
        // it inside the per-item loop would rebuild it for every document.
        if found.is_none() && ensure_index(state, headers, &index).await? {
            let engine = state.engine.clone();
            let target = index.clone();
            found = blocking(move || engine.schema_of(&target)).await.ok();
        }
        let Some(info) = found else {
            // The index does not exist; the per-item loop says so.
            continue;
        };
        let mut schema = info;
        let mut additions = Vec::new();
        for doc in docs {
            let missing = wagon_es::dynamic::missing_fields(&schema, doc)?;
            if !missing.is_empty() {
                schema.fields.extend(missing.iter().cloned());
                additions.extend(missing);
            }
        }
        if !additions.is_empty() {
            crate::replicate::add_fields(state, headers, &index, additions, true).await?;
        }
    }
    Ok(())
}

/// Check that this caller may touch an index the *body* named.
///
/// A path like `/{index}/_bulk` or `/{index}/_msearch` carries an index, and
/// the guard checks the caller against that one before the handler runs. But
/// the path index is only a default: an action line or a search header may
/// name another, and until this existed nothing checked those. A key granted
/// `write` on one index could send `{"index":{"_index":"other"}}` to
/// `/{index}/_bulk` and the document landed in `other`.
///
/// Fails closed. If credentials are configured and no identity reached the
/// handler, that is a bug in the chain rather than permission to proceed, so
/// it is refused.
fn authorize_index(
    state: &AppState,
    caller: Option<&crate::guard::Caller>,
    action: wagon_auth::Action,
) -> ApiResult<()> {
    if state.auth.is_open() {
        return Ok(());
    }
    let Some(who) = caller else {
        return Err(ApiError(WagonError::Forbidden(
            "this request names an index in its body and carries no identity \
             to check against"
                .to_string(),
        )));
    };
    state
        .auth
        .authorize(&who.0, &action)
        .map_err(|e| ApiError(WagonError::Forbidden(e.to_string())))
}

/// The write a bulk line amounts to, with only the parts that place it.
///
/// Placed by the engine's own rule rather than a second copy of it here. The
/// copy asked for a node to *read* from, so a line sent to a node holding a
/// replica of its shard was applied there and never reached the primary; and
/// it placed a delete by its id on an index routed by a field, where the id
/// says nothing.
fn placement_of(
    schema: &wagon_core::schema::IndexSchema,
    op: &wagon_es::bulk::BulkOp,
) -> Option<WriteOp> {
    use wagon_es::bulk::Action;
    let id = DocId::from(given_id(op, &schema.id_field)?);
    let document = || {
        let mut fields = std::collections::BTreeMap::new();
        if let Some(field) = &schema.routing_field {
            if let Some(v) = op.doc.as_ref().and_then(|d| d.get(field)) {
                let value = wagon_es::coerce::value_for(schema, field, v).ok()?;
                fields.insert(field.clone(), value);
            }
        }
        let id = id.clone();
        Some(wagon_core::doc::Document { id, fields })
    };
    Some(match op.action {
        Action::Delete => WriteOp::Delete {
            id,
            if_version: None,
        },
        Action::Index | Action::Create => WriteOp::Index {
            doc: document()?,
            if_version: None,
        },
        Action::Update => WriteOp::Update {
            upsert: op.doc_as_upsert.then(document).flatten(),
            id,
            ops: Vec::new(),
            if_version: None,
        },
    })
}

/// Re-encode chosen lines of a batch as Elasticsearch ndjson.
///
/// A forwarded line has to arrive naming its own index, because the node
/// receiving it was given no path to default to.
fn reencode(ops: &[wagon_es::bulk::BulkOp], which: &[usize], index: &str) -> String {
    let mut out = String::new();
    for &i in which {
        let op = &ops[i];
        let mut action = serde_json::Map::new();
        action.insert("_index".into(), json!(index));
        if let Some(id) = &op.id {
            action.insert("_id".into(), json!(id));
        }
        // Dropping these would turn a write the caller guarded into one that
        // always wins.
        if let (Some(seq), Some(term)) = (op.if_seq_no, op.if_primary_term) {
            action.insert("if_seq_no".into(), json!(seq));
            action.insert("if_primary_term".into(), json!(term));
        }
        out.push_str(&json!({op.action.as_str(): Value::Object(action)}).to_string());
        out.push('\n');
        if op.action != wagon_es::bulk::Action::Delete {
            let mut doc = op.doc.clone().unwrap_or(Value::Object(Default::default()));
            // Parsing unwrapped it, and the node this goes to parses it again.
            if op.action == wagon_es::bulk::Action::Update {
                doc = json!({"doc": doc, "doc_as_upsert": op.doc_as_upsert});
            }
            out.push_str(&doc.to_string());
            out.push('\n');
        }
    }
    out
}

async fn bulk_inner(
    state: AppState,
    headers: &axum::http::HeaderMap,
    caller: Option<crate::guard::Caller>,
    default_index: Option<String>,
    params: UrlQuery<RefreshParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    // Before anything is written, so a batch is never half-applied and then
    // refused over its query string. The value was matched against a list of
    // the three spellings that mean "refresh" and anything else fell through
    // to no refresh at all, so `?refresh=ture` wrote the batch and left it
    // unsearchable, with a 200 and nothing to say the request had not been
    // understood -- the same typo hole the single-document routes had.
    let refresh = params.refresh()?;
    params.no_external_versioning()?;

    let text =
        std::str::from_utf8(&body).map_err(|e| bad(format!("the bulk body is not UTF-8: {e}")))?;
    let mut ops = wagon_es::bulk::parse(text)?;

    let started = Instant::now();
    let mut items = Vec::with_capacity(ops.len());
    let mut errored = false;
    let mut touched: Vec<String> = Vec::new();
    // Indices this caller named but may not write to, so the check is paid
    // once however many lines name them.
    let mut refused: Vec<String> = Vec::new();
    let mut refusal: Option<String> = None;

    // Dynamic mapping, once for the batch rather than once per document.
    // Adding a field rebuilds the index, so a thousand documents that between
    // them introduce thirty fields should cost one rebuild, not thirty.
    declare_missing_fields(&state, headers, caller.as_ref(), &default_index, &ops).await?;

    // An index whose shards are not all here needs its lines sorted by the
    // node that can apply them. Sorted and sent on in one request per node,
    // not one per document: a batch spanning three nodes costs three
    // requests however many documents it carries.
    //
    // Without this, a sharded index worked through the native `_bulk` and
    // refused through this one, per item, with "forwarding between nodes is
    // not built yet" -- which is the surface most people arrive on.
    //
    // A batch that is already a forward is never forwarded again. The node
    // that sent it placed every line in it, so a second placement here
    // would mean the two disagree, and bouncing it back is the one outcome
    // guaranteed not to converge.
    let mut forwarded: Vec<Option<Value>> = vec![None; ops.len()];
    if crate::forward::Peers::already_forwarded(headers).is_none() {
        use std::collections::BTreeMap;
        let mut remote: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        let mut schemas: BTreeMap<String, Option<wagon_core::schema::IndexSchema>> =
            BTreeMap::new();
        for (i, op) in ops.iter_mut().enumerate() {
            let Some(named) = op.index.clone().or_else(|| default_index.clone()) else {
                continue;
            };
            let Ok(target) = state.aliases.resolve_one(&named) else {
                continue;
            };
            if !state.engine.is_distributed(&target) {
                continue;
            }
            if !schemas.contains_key(&target) {
                let engine = state.engine.clone();
                let t = target.clone();
                schemas.insert(
                    target.clone(),
                    blocking(move || engine.schema_of(&t)).await.ok(),
                );
            }
            let Some(schema) = &schemas[&target] else {
                continue;
            };
            // Named before it is placed: the id is what places it, on an index
            // with no routing field of its own.
            if op.id.is_none() {
                op.id = generated_id(schema, op);
            }
            // A line that cannot be placed stays here, where applying it says
            // why.
            let placed = placement_of(schema, op)
                .and_then(|write| state.engine.route_op_to_peer(&target, &write).ok()?);
            if let Some(url) = placed {
                remote.entry((url, target)).or_default().push(i);
            }
        }

        for ((url, target), which) in remote {
            let body = reencode(&ops, &which, &target);
            let path = format!("/{target}/_bulk");
            let auth = crate::forward::Peers::authorization(headers);
            // `refresh` travels with the batch. Without it the caller who
            // asked for a refresh got one on this node and not on the nodes
            // the rest of their documents went to, so a read straight after
            // the write found some of them -- which is worse than not
            // refreshing at all, because it looks like it worked.
            let query = params.refresh.as_deref().map(|r| format!("refresh={r}"));
            let sent = state
                .peers
                .forward(
                    &url,
                    &path,
                    query.as_deref(),
                    axum::body::Bytes::from(body),
                    "application/x-ndjson",
                    auth.as_deref(),
                )
                .await;
            // One failure fails only the lines that were going there. The
            // rest of the batch is applied and reported, because that is
            // what per-item reporting is for.
            let answer: Option<Vec<Value>> = match sent {
                Ok((status, bytes)) if status.is_success() => {
                    serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.get("items").and_then(Value::as_array).cloned())
                }
                _ => None,
            };
            for (n, &i) in which.iter().enumerate() {
                forwarded[i] = Some(match answer.as_ref().and_then(|a| a.get(n)) {
                    Some(item) => item.clone(),
                    None => json!({ops[i].action.as_str(): {
                        "_index": target,
                        "_id": ops[i].id,
                        "status": 503,
                        "error": {
                            "type": "unavailable_shards_exception",
                            "reason": format!(
                                "this line belongs to a shard on node at {url}, which did \
                                 not apply it. The other lines in this batch were applied."),
                        }
                    }}),
                });
            }
        }
    }

    for (position, op) in ops.iter().enumerate() {
        // Applied by the node that owns its shard; its answer is this
        // line's answer.
        if let Some(item) = forwarded[position].take() {
            if item
                .as_object()
                .and_then(|o| o.values().next())
                .and_then(|v| v.get("error"))
                .is_some()
            {
                errored = true;
            }
            items.push(item);
            continue;
        }
        let op = op.clone();
        let named = op
            .index
            .clone()
            .or_else(|| default_index.clone())
            .ok_or_else(|| bad("a bulk action names no index, and neither did the path"))?;
        let target = state.aliases.resolve_one(&named)?;
        if !touched.contains(&target) && !refused.contains(&target) {
            // First time this batch has named this index: check the caller
            // may write to it, because the guard only saw the path. A
            // refusal is this item's error rather than the request's --
            // earlier lines have already been applied, and bulk reports per
            // item for exactly that reason.
            if let Err(e) = authorize_index(
                &state,
                caller.as_ref(),
                wagon_auth::Action::Write(target.clone()),
            ) {
                refused.push(target.clone());
                refusal = Some(e.0.to_string());
            } else {
                touched.push(target.clone());
            }
        }
        if refused.contains(&target) {
            errored = true;
            items.push(json!({op.action.as_str(): {
                "_index": named,
                "_id": op.id,
                "status": 403,
                "error": {
                    "type": "security_exception",
                    "reason": refusal.clone().unwrap_or_else(
                        || format!("not permitted to write to {target}")),
                }
            }}));
            continue;
        }

        let result = apply_one(&state, headers, &target, &op).await;
        let action = op.action.as_str();
        match result {
            // `_version` was the literal 1 on every line, and the status
            // was 201 on everything but a delete. A client that reads the
            // version back for optimistic concurrency was handed 1 for a
            // document on its fifth revision, and an update of a document
            // that already existed reported "created" with 201.
            Ok((id, ack)) => {
                let mut item = json!({
                "_index": named, "_id": id,
                "_version": ack.version,
                "result": result_word(op.action, ack.created),
                "status": match op.action {
                    wagon_es::bulk::Action::Delete => 200,
                    _ if ack.created => 201,
                    _ => 200,
                },
                "_primary_term": PRIMARY_TERM,
                "_shards": {"total": 1, "successful": 1, "failed": 0}
                });
                if item["_version"].is_null() {
                    item.as_object_mut().unwrap().remove("_version");
                } else {
                    // What a client sends back as `if_seq_no`.
                    item["_seq_no"] = json!(ack.seq);
                }

                items.push(json!({ action: item }));
            }
            // Elasticsearch answers a bulk delete of a document that is not
            // there with `result: "not_found"` and status 404, carries no
            // `error`, and leaves the batch's `errors` false: deleting
            // something already gone is the ordinary outcome of idempotent
            // cleanup, not a failure. This reported it as a failed item and
            // flipped `errors` to true, so a client retrying its own
            // cleanup saw the whole batch fail over work that was done.
            Err(e)
                if op.action == wagon_es::bulk::Action::Delete
                    && crate::error::error_type(&e.0) == "doc_not_found" =>
            {
                let id = op.id.as_deref().unwrap_or_default();
                let mut item = nothing_to_delete(&named, id);
                item["status"] = json!(404);
                items.push(json!({ action: item }));
            }
            Err(e) => {
                errored = true;
                // The item carries its own error type, not a blanket one: a
                // client has to be able to tell "this index does not exist yet",
                // which it fixes by creating it, from "this document is wrong",
                // which it cannot fix by retrying.
                let status = e.status().as_u16();
                let wagon_kind = crate::error::error_type(&e.0);
                let kind = create_error_type(wagon_kind);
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
    // `wait_for` is answered by refreshing too: the caller asked to be able
    // to see the write, and doing it now rather than at the next scheduled
    // commit gives them that sooner, not later.
    if refresh != super::Refresh::No {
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

/// Elasticsearch reports what the write did, not what was asked for: an
/// `index` of a document that already existed is `updated`, and an `update`
/// that created one through `doc_as_upsert` is `created`.
fn result_word(action: wagon_es::bulk::Action, created: bool) -> &'static str {
    use wagon_es::bulk::Action;
    match action {
        Action::Delete => "deleted",
        _ if created => "created",
        _ => "updated",
    }
}

/// Turn one bulk operation into a Wagon write.
/// Elasticsearch's `_primary_term`, which this server always reports.
///
/// A primary term counts how many times a shard's primary has been
/// reassigned. Nothing here reassigns one, so it never moves off its initial
/// value, and a client that sends any other value is guarding against a
/// handover that cannot have happened.
pub(crate) const PRIMARY_TERM: u64 = 1;

/// Translate `if_seq_no` / `if_primary_term` into the document store's
/// `if_version` precondition.
///
/// What a client needs from `_seq_no` is that no two states of a document have
/// the same one, a document deleted and made again included. See
/// [`wagon_core::version::seq`].
///
/// The pair must be given together, as Elasticsearch requires. Accepting
/// one alone and ignoring it is the failure this whole function exists to
/// prevent: the caller asked for a guarded write and would get an unguarded
/// one, with a 200 saying it worked.
fn precondition(
    id: &str,
    if_seq_no: Option<u64>,
    if_primary_term: Option<u64>,
) -> ApiResult<Option<u64>> {
    match (if_seq_no, if_primary_term) {
        (None, None) => Ok(None),
        (Some(seq), Some(term)) => {
            if seq == 0 {
                // No document is ever at zero here, and to the document store a
                // zero means that there must be none.
                return Err(ApiError::from(wagon_core::WagonError::VersionConflict {
                    id: id.to_string(),
                    expected: 0,
                    actual: 1,
                }));
            }
            if term != PRIMARY_TERM {
                // A term that cannot match is a precondition that cannot
                // hold, and the honest answer is the conflict rather than a
                // complaint about the request: the client's reasoning was
                // sound, its premise about this server is not.
                return Err(ApiError::from(wagon_core::WagonError::VersionConflict {
                    id: id.to_string(),
                    expected: term,

                    actual: PRIMARY_TERM,
                }));
            }
            Ok(Some(seq))
        }
        _ => Err(bad(
            "`if_seq_no` and `if_primary_term` must be given together",
        )),
    }
}

async fn apply_one(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    index: &str,
    op: &wagon_es::bulk::BulkOp,
) -> ApiResult<(String, crate::engine::WriteAck)> {
    let (id, write) = as_write(state, headers, index, op).await?;
    let engine = state.engine.clone();
    let target = index.to_string();
    let ack = blocking(move || engine.apply(&target, write)).await?;
    Ok((id, ack))
}

/// What became of a write naming one document.
enum Written {
    Here(String, crate::engine::WriteAck),
    /// Another node leads the document's shard. This is its answer.
    There(Response),
}

/// Apply one single-document request on whichever node leads its shard.
///
/// `verb` is the path segment the request came in on, and the request sent on
/// always names the id: a document this node has just named is placed by that
/// name, and has to arrive with it.
async fn write_one(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    index: &str,
    op: &wagon_es::bulk::BulkOp,
    verb: &str,
    query: Option<&str>,
    body: Bytes,
) -> ApiResult<Written> {
    let (id, write) = as_write(state, headers, index, op).await?;
    let request = relay::Request {
        method: match op.action {
            wagon_es::bulk::Action::Delete => axum::http::Method::DELETE,
            _ => axum::http::Method::POST,
        },
        path: relay::path(&[index, verb, &id]),
        query,
        body,
    };
    if let Some(theirs) = relay::write(state, headers, index, &write, request).await? {
        return Ok(Written::There(theirs));
    }
    let engine = state.engine.clone();
    let target = index.to_string();
    let ack = blocking(move || engine.apply(&target, write)).await?;
    Ok(Written::Here(id, ack))
}

/// The engine's write for one Elasticsearch operation, and the id it names.
async fn as_write(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    index: &str,
    op: &wagon_es::bulk::BulkOp,
) -> ApiResult<(String, WriteOp)> {
    use wagon_es::bulk::Action;

    let mut schema = {
        let engine = state.engine.clone();
        let target = index.to_string();
        match blocking(move || engine.schema_of(&target)).await {
            Ok(schema) => schema,
            // An index that is not there may be one a template describes.
            // Asked only once the engine has said it does not exist, so a
            // write to an index that does exist -- which is nearly every
            // write -- pays nothing for the possibility.
            Err(missing) => {
                if !ensure_index(state, headers, index).await? {
                    return Err(missing);
                }
                let engine = state.engine.clone();
                let target = index.to_string();
                blocking(move || engine.schema_of(&target)).await?
            }
        }
    };
    let id_field = schema.id_field.clone();

    // Dynamic mapping: Elasticsearch adds a field the first time it sees one,
    // and clients rely on it. Wagon will not take a field it was not told about,
    // and there is no second chance -- an undeclared value is not kept anywhere
    // for a later rebuild to find -- so the schema grows before the write, not
    // after it.
    if let Some(obj) = op.doc.as_ref().and_then(|d| d.as_object()) {
        let missing = wagon_es::dynamic::missing_fields(&schema, obj)?;
        if !missing.is_empty() {
            schema.fields =
                crate::replicate::add_fields(state, headers, index, missing, true).await?;
        }
    }

    let if_version = precondition(
        op.id.as_deref().unwrap_or_default(),
        op.if_seq_no,
        op.if_primary_term,
    )?
    .map(wagon_core::version::if_seq);

    if if_version.is_some() && op.action == Action::Create {
        return Err(bad(
            "`create` already requires the document to be absent, so it cannot \
             also carry `if_seq_no`",
        ));
    }

    match op.action {
        Action::Delete => {
            let id = op
                .id
                .clone()
                .ok_or_else(|| bad("a bulk delete needs an `_id`"))?;
            let write = WriteOp::Delete {
                id: DocId::from(id.clone()),
                if_version,
            };
            Ok((id, write))
        }

        Action::Index | Action::Create | Action::Update => {
            let partial = op.action == Action::Update;
            let doc = op
                .doc
                .clone()
                .ok_or_else(|| bad("this bulk action needs a document"))?;
            let obj = doc
                .as_object()
                .ok_or_else(|| bad("a bulk document must be an object"))?;

            let id = given_id(op, &id_field)
                .or_else(|| generated_id(&schema, op))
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
                fields.insert(k.clone(), wagon_es::coerce::value_for(&schema, k, v)?);
            }
            // One value indexed several ways: a document carries `title`, and
            // the mapping's `title.analyzed` and `title.keyword` are filled from
            // it, exactly as OpenSearch would. A search library's queries name
            // the subfields and never the parent, so without this they would
            // match nothing.
            wagon_es::coerce::derive_multi_fields(&schema, obj, &mut fields)?;

            // The id must also be present as the schema's id field, which is
            // what Wagon searches and sorts on. It goes through the same
            // conversion, because a numeric id belongs in a numeric field as a
            // number rather than as the string it arrived on the wire as.
            fields.insert(
                id_field.clone(),
                wagon_es::coerce::value_for(
                    &schema,
                    &id_field,
                    &serde_json::Value::String(id.clone()),
                )?,
            );

            let document = wagon_core::doc::Document {
                id: DocId::from(id.clone()),
                fields,
            };

            // An Elasticsearch `update` merges `doc` into the document that is
            // there. This arm used to fall through to `WriteOp::Index` with the
            // rest, which replaces it -- so updating one field dropped every
            // field the caller had not mentioned, answered `"result": "updated"`
            // with `errors: false`, and lost the data silently. That is the
            // first call a migration makes after a bulk load.
            //
            // `WriteOp::Update` is the same read-modify-write the native
            // `_update` uses, which reads the document store rather than
            // rebuilding from the index, so an unstored field survives here too.
            let write = if partial {
                let ops = document
                    .fields
                    .iter()
                    // The id field is skipped. Every write through this
                    // function has the id put into the document as a field,
                    // because that is what Wagon searches and sorts on -- but as
                    // an update op it is a write to the id field, which the
                    // engine refuses, so an ordinary partial update that never
                    // mentioned the id failed with "field `id` is the id field
                    // and cannot be updated". It is already the identity of the
                    // document being updated, and an update cannot change it.
                    .filter(|(field, _)| **field != id_field)
                    .map(|(field, value)| wagon_core::event::UpdateOp::Set {
                        field: field.clone(),
                        value: value.clone(),
                    })
                    .collect::<Vec<_>>();
                WriteOp::Update {
                    id: DocId::from(id.clone()),
                    ops,
                    // Without `doc_as_upsert` an update of a document that is
                    // not there fails the line, as Elasticsearch's does.
                    upsert: match &op.upsert {
                        Some(new) if !op.doc_as_upsert => {
                            let new = wagon_es::bulk::BulkOp {
                                action: Action::Index,
                                doc: Some(new.clone()),
                                upsert: None,
                                if_seq_no: None,
                                if_primary_term: None,
                                ..op.clone()
                            };
                            let (_, new) = Box::pin(as_write(state, headers, index, &new)).await?;
                            let WriteOp::Index { doc: new, .. } = new else {
                                unreachable!("asked for an index")
                            };
                            // The store writes the changes on top of what it
                            // was given to start from.
                            if document
                                .fields
                                .iter()
                                .any(|(k, v)| new.fields.get(k) != Some(v))
                            {
                                return Err(bad(
                                    "an `_update` with an `upsert` that lacks a field of `doc`, \
                                     or has another value for it, is not supported: the new \
                                     document would have those of `doc`",
                                ));
                            }
                            Some(new)
                        }
                        _ => op.doc_as_upsert.then(|| document.clone()),
                    },
                    if_version,
                }
            } else {
                WriteOp::Index {
                    doc: document,
                    // `create` means create: Elasticsearch refuses an id that
                    // is already there with a 409 rather than replacing it,
                    // and that refusal is the whole reason the action exists.
                    // This passed `None` for every action, so `create`
                    // overwrote, reported success, and told a client that
                    // replaying a bulk file to recover from a partial failure
                    // was safe when it had just destroyed newer data.
                    //
                    // `Some(0)` is the store's existing spelling of "must not
                    // exist", and the conflict it raises already maps to
                    // `version_conflict_engine_exception` with 409.
                    //
                    // `create` and `if_seq_no` are refused together above:
                    // one says the document must be absent and the other
                    // says it must be at a given version, so a line asking
                    // for both is a mistake rather than a stricter request.
                    if_version: if_version.or_else(|| (op.action == Action::Create).then_some(0)),
                }
            };

            Ok((id, write))
        }
    }
}

/// The id a write names: on the action line, in the document under the schema's
/// id field, or under Elasticsearch's `_id`.
fn given_id(op: &wagon_es::bulk::BulkOp, id_field: &str) -> Option<String> {
    let in_doc = |key: &str| op.doc.as_ref()?.get(key).and_then(value_as_id);
    op.id
        .clone()
        .or_else(|| in_doc(id_field))
        .or_else(|| in_doc("_id"))
}

/// An id for a write that names none, as Elasticsearch gives one.
///
/// `None` where one would be wrong: an update or a delete is about a document
/// that already has an id, a conditional write has to say which document it
/// guards, and an id field that holds numbers cannot hold this.
///
/// Time-ordered, so the ids of one load sort together and share prefixes in
/// the term dictionary, where random ones would share nothing.
fn generated_id(
    schema: &wagon_core::schema::IndexSchema,
    op: &wagon_es::bulk::BulkOp,
) -> Option<String> {
    use wagon_core::schema::FieldType;
    let creates = matches!(
        op.action,
        wagon_es::bulk::Action::Index | wagon_es::bulk::Action::Create
    );
    let holds_text = schema
        .field(&schema.id_field)
        .is_none_or(|f| matches!(f.ftype, FieldType::Keyword { .. }));
    let conditional = op.if_seq_no.is_some() || op.if_primary_term.is_some();
    let named = given_id(op, &schema.id_field).is_some();
    (creates && holds_text && !conditional && !named)
        .then(|| uuid::Uuid::now_v7().simple().to_string())
}

fn value_as_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `GET /{index}/_doc/{id}`
/// `_source_includes` / `_source_excludes`: a comma-separated field list.
///
/// Elasticsearch accepts these on search and on a get, alongside the `_source`
/// object in a search body. They used to be ignored here, which meant a caller
/// that asked for a field to be left out was handed it anyway, with HTTP 200
/// and nothing to say the instruction had been dropped.
fn source_param(params: &std::collections::HashMap<String, String>, key: &str) -> Vec<String> {
    params
        .get(key)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Narrow and then remove, as Elasticsearch does: a field named in both lists
/// is left out.
fn filter_source(source: &mut Value, includes: &[String], excludes: &[String]) {
    use wagon_core::names::covers;
    let Some(map) = source.as_object_mut() else {
        return;
    };
    if !includes.is_empty() {
        map.retain(|k, _| includes.iter().any(|f| covers(f, k)));
    }
    map.retain(|k, _| !excludes.iter().any(|f| covers(f, k)));
}

/// Which part of a document's source a read asked for.
#[derive(Clone)]
struct SourceWanted {
    any: bool,
    includes: Vec<String>,
    excludes: Vec<String>,
}

impl SourceWanted {
    /// From `_source`, `_source_includes` and `_source_excludes` in a URL.
    fn from_params(params: &std::collections::HashMap<String, String>) -> Self {
        let mut includes = source_param(params, "_source_includes");
        // `?_source=` is the short spelling of the same thing, and it was the
        // one that did nothing: `?_source=title` handed back every field and
        // `?_source=false` handed back the body a caller had just asked not to
        // be sent. `_source_includes` beside it worked, so the two spellings of
        // one instruction disagreed.
        let any = params.get("_source").map(String::as_str) != Some("false");
        if any && params.get("_source").map(String::as_str) != Some("true") {
            includes.extend(source_param(params, "_source"));
        }
        SourceWanted {
            any,
            includes,
            excludes: source_param(params, "_source_excludes"),
        }
    }

    /// From the `_source` of one document in a multi-get body.
    fn from_body(v: &Value) -> ApiResult<Self> {
        let names = |v: Option<&Value>| -> ApiResult<Vec<String>> {
            match v {
                None => Ok(Vec::new()),
                Some(Value::String(one)) => Ok(vec![one.clone()]),
                Some(Value::Array(many)) if many.iter().all(Value::is_string) => Ok(many
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()),
                Some(_) => Err(bad("`_source` names fields as a string or a list of them")),
            }
        };
        let (any, includes, excludes) = match v {
            Value::Bool(any) => (*any, Vec::new(), Vec::new()),
            Value::Object(o) => (
                true,
                names(o.get("includes").or_else(|| o.get("include")))?,
                names(o.get("excludes").or_else(|| o.get("exclude")))?,
            ),
            other => (true, names(Some(other))?, Vec::new()),
        };
        Ok(SourceWanted {
            any,
            includes,
            excludes,
        })
    }

    fn of(&self, source: Value) -> Option<Value> {
        self.any.then(|| {
            let mut source = source;
            filter_source(&mut source, &self.includes, &self.excludes);
            source
        })
    }
}

/// `GET|POST /_mget` -- documents by id, each naming its own index.
pub async fn mget(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    mget_inner(state, headers, caller.map(|c| c.0), None, params, body).await
}

/// `GET|POST /{index}/_mget` -- a document may leave its index to the path.
pub async fn mget_for_index(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(index): Path<String>,
    caller: Option<axum::Extension<crate::guard::Caller>>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let caller = caller.map(|c| c.0);
    mget_inner(state, headers, caller, Some(index), params, body).await
}

async fn mget_inner(
    state: AppState,
    headers: axum::http::HeaderMap,
    caller: Option<crate::guard::Caller>,
    path_index: Option<String>,
    params: std::collections::HashMap<String, String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    struct Asked {
        index: String,
        id: String,
        source: SourceWanted,
    }
    let raw: Value = serde_json::from_slice(&body)?;
    let default = SourceWanted::from_params(&params);
    let id_of = |v: &Value| value_as_id(v).ok_or_else(|| bad("an `_id` is a string or a number"));

    let mut asked: Vec<Asked> = Vec::new();
    match (raw.get("docs"), raw.get("ids")) {
        (Some(Value::Array(docs)), None) => {
            for doc in docs {
                // Refused rather than ignored, `routing` above all: the
                // document would be reported missing when it is only elsewhere.
                let known = ["_index", "_id", "_source"];
                let keys = doc.as_object().into_iter().flat_map(|o| o.keys());
                if let Some(other) = keys.into_iter().find(|k| !known.contains(&k.as_str())) {
                    return Err(bad(format!(
                        "`{other}` is not supported on a document in `_mget`"
                    )));
                }
                let index = match doc.get("_index") {
                    None => path_index.clone(),
                    Some(v) => v.as_str().map(str::to_string),
                };
                let index = index.ok_or_else(|| {
                    bad("a document in `_mget` names no index, and neither did the path")
                })?;
                asked.push(Asked {
                    index,
                    id: id_of(doc.get("_id").unwrap_or(&Value::Null))?,
                    source: match doc.get("_source") {
                        Some(v) => SourceWanted::from_body(v)?,
                        None => default.clone(),
                    },
                });
            }
        }
        (None, Some(Value::Array(ids))) => {
            let index = path_index
                .ok_or_else(|| bad("`ids` needs an index in the path: `/{index}/_mget`"))?;
            for id in ids {
                asked.push(Asked {
                    index: index.clone(),
                    id: id_of(id)?,
                    source: default.clone(),
                });
            }
        }
        _ => return Err(bad("`_mget` takes a list, either `docs` or `ids`")),
    }
    if asked.is_empty() {
        return Err(bad("`_mget` was given no documents to get"));
    }

    // One read per index, so a page of ids costs one pass over the store and
    // not one per document.
    let mut by_index: std::collections::BTreeMap<&str, Vec<usize>> = Default::default();
    for (slot, a) in asked.iter().enumerate() {
        by_index.entry(&a.index).or_default().push(slot);
    }
    let mut docs: Vec<Value> = vec![Value::Null; asked.len()];
    for (name, slots) in by_index {
        // An index that cannot be read fails its own documents, which is how
        // Elasticsearch answers a page that names several.
        let read = async {
            let target = state.aliases.resolve_one(name)?;
            // The guard saw only the path. See `authorize_index`.
            authorize_index(
                &state,
                caller.as_ref(),
                wagon_auth::Action::Read(target.clone()),
            )?;
            let ids = slots.iter().map(|&s| DocId::from(asked[s].id.clone()));
            super::read::docs_by_id(&state, &headers, &target, ids.collect()).await
        };
        match read.await {
            Ok(items) => {
                for (&slot, item) in slots.iter().zip(items) {
                    let mut doc = json!({"_index": name, "_id": item.id, "found": item.found});
                    if let Some(version) = item.version {
                        doc["_version"] = json!(version);
                        doc["_seq_no"] = json!(item.seq_no.unwrap_or(version));
                        doc["_primary_term"] = json!(PRIMARY_TERM);
                    }
                    if let Some(source) = item.source.and_then(|s| asked[slot].source.of(s)) {
                        doc["_source"] = source;
                    }
                    docs[slot] = doc;
                }
            }
            Err(e) => {
                let kind = es_error_type(crate::error::error_type(&e.0));
                for slot in slots {
                    docs[slot] = json!({
                        "_index": name, "_id": asked[slot].id,
                        "error": {"type": kind, "reason": e.0.to_string()}
                    });
                }
            }
        }
    }
    Ok(Json(json!({ "docs": docs })))
}

pub async fn get_doc(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((name, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let index = state.aliases.resolve_one(&name)?;
    let request = relay::Request {
        method: axum::http::Method::GET,
        path: relay::path(&[&index, "_doc", &id]),
        query: query.as_deref(),
        body: Bytes::new(),
    };
    if let Some(theirs) = relay::read(&state, &headers, &index, &id, request).await? {
        return Ok(theirs);
    }
    let engine = state.engine.clone();
    let target = index.clone();
    let did = DocId::from(id.clone());
    let found = blocking(move || engine.doc_get(&target, &did)).await?;
    let wanted = SourceWanted::from_params(&params);
    Ok(match found {
        Some(doc) => {
            let mut body = json!({
                "_index": name, "_id": id, "_version": doc.version,
                // The pair a conditional write needs. Without them on
                // the read there is no way to start a read-modify-write
                // that the server can refuse, so the guard existed and
                // nothing could reach it.
                "_seq_no": doc.seq, "_primary_term": PRIMARY_TERM,
                "found": true
            });
            if let Some(source) = wanted.of(doc.source) {
                body["_source"] = source;
            }
            (StatusCode::OK, Json(body)).into_response()
        }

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
    headers: axum::http::HeaderMap,
    Path((name, id)): Path<(String, String)>,
    params: UrlQuery<RefreshParams>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    if params.creates()? {
        let path = Path((name, id));
        return create_doc(State(state), headers, path, params, RawQuery(query), body).await;
    }
    let doc: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let refresh = params.refresh()?;
    let (if_seq_no, if_primary_term) = match params.precondition(&id)? {
        Some(seq) => (Some(seq), Some(PRIMARY_TERM)),
        None => (None, None),
    };
    let op = wagon_es::bulk::BulkOp {
        action: wagon_es::bulk::Action::Index,
        index: Some(index.clone()),
        id: Some(id.clone()),
        doc: Some(doc),
        doc_as_upsert: false,
        upsert: None,
        if_seq_no,
        if_primary_term,
    };
    let raw = query.as_deref();
    let ack = match write_one(&state, &headers, &index, &op, "_doc", raw, body).await? {
        Written::Here(_, ack) => ack,
        Written::There(theirs) => return Ok(theirs),
    };
    super::settle(&state, &index, ack.offset, refresh).await?;
    Ok(written(&name, &id, &ack))
}

/// The answer to a write that may have made the document or changed it.
fn written(index: &str, id: &str, ack: &crate::engine::WriteAck) -> Response {
    let (status, result) = if ack.created {
        (StatusCode::CREATED, "created")
    } else {
        (StatusCode::OK, "updated")
    };
    (status, Json(doc_write_response(index, id, ack, result))).into_response()
}

/// The body every single-document write answers with.
///
/// `_seq_no` and `_primary_term` are here because a client cannot do a
/// conditional write without them: it reads them off one response and sends
/// them back on the next. Leaving them out of the write responses while
/// accepting them on the way in would make the guard reachable only by a
/// client that had done a separate `GET` first.
fn doc_write_response(index: &str, id: &str, ack: &crate::engine::WriteAck, result: &str) -> Value {
    let mut body = json!({
        "_index": index, "_id": id, "_version": ack.version,
        "result": result,
        "_primary_term": PRIMARY_TERM,
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    });
    match ack.seq {
        Some(v) => {
            body["_seq_no"] = json!(v);
        }
        // No version means the write did not touch the document store, so
        // there is no sequence number to quote and a made-up one would be
        // worse than none: a client would send it back as a precondition.
        None => {
            body.as_object_mut().expect("object").remove("_version");
        }
    }
    body
}

/// What a delete of a document that is not there answers.
///
/// Typed clients refuse an answer without a version. OpenSearch gives 1 to a
/// document it never saw, and a sequence number of 0 guards nothing here: see
/// [`precondition`].
fn nothing_to_delete(index: &str, id: &str) -> Value {
    json!({
        "_index": index, "_id": id, "_version": 1, "result": "not_found",
        "_seq_no": 0, "_primary_term": PRIMARY_TERM,
        "_shards": {"total": 1, "successful": 1, "failed": 0}
    })
}

/// `DELETE /{index}/_doc/{id}`
pub async fn delete_doc(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((name, id)): Path<(String, String)>,
    params: UrlQuery<RefreshParams>,
    RawQuery(query): RawQuery,
) -> ApiResult<Response> {
    let index = state.aliases.resolve_one(&name)?;
    let refresh = params.refresh()?;
    let guarded = params.precondition(&id)?.is_some();
    let op = wagon_es::bulk::BulkOp {
        action: wagon_es::bulk::Action::Delete,
        index: Some(index.clone()),
        id: Some(id.clone()),
        doc: None,
        doc_as_upsert: false,
        upsert: None,
        if_seq_no: params.if_seq_no,
        if_primary_term: params.if_primary_term,
    };

    // Elasticsearch answers a delete of a document that is not there with a
    // 404 whose body is `result: "not_found"` -- a result, not an error
    // envelope. This raised `document_missing_exception`, so a client doing
    // idempotent cleanup could not tell "already gone", which is fine, from a
    // request it got wrong.
    let raw = query.as_deref();
    let ack = match write_one(&state, &headers, &index, &op, "_doc", raw, Bytes::new()).await {
        Ok(Written::Here(_, ack)) => Some(ack),
        Ok(Written::There(theirs)) => return Ok(theirs),
        // A delete asked to hold a precondition and refused by it is a real
        // failure, not "already gone": the document is there, at a version
        // the caller did not expect. Letting it fall into the arm below
        // would answer `not_found` for a document that plainly exists.
        Err(e) if crate::error::error_type(&e.0) == "doc_not_found" && !guarded => None,
        Err(e) => return Err(e),
    };
    if let Some(ack) = &ack {
        super::settle(&state, &index, ack.offset, refresh).await?;
    }
    if let Some(ack) = &ack {
        Ok(Json(doc_write_response(&name, &id, ack, "deleted")).into_response())
    } else {
        Ok((StatusCode::NOT_FOUND, Json(nothing_to_delete(&name, &id))).into_response())
    }
}

/// `POST /{index}/_delete_by_query`
pub async fn delete_by_query(
    State(state): State<AppState>,
    Path(name): Path<String>,
    UrlQuery(params): UrlQuery<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    // Refused here as everywhere else, and most of all here. A `?q=` that
    // this route had parsed would have named the documents to delete; one
    // it ignored used to fail on the empty body with "EOF while parsing a
    // value", which says nothing about the query the caller thought they
    // had sent, on the one endpoint where guessing again is expensive.
    reject_uri_query(&params)?;
    check_by_query_params("_delete_by_query", &params)?;
    if body.is_empty() {
        return Err(bad("`_delete_by_query` needs a query in the body, as \
             `{\"query\": {...}}`"));
    }
    let raw: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let query = match raw.get("query") {
        Some(q) => wagon_es::query::translate_query_at(q, &request_ctx(&state, &index))?,
        None => {
            return Err(bad(
                "`_delete_by_query` with no query would delete everything; send \
                 `{\"query\": {\"match_all\": {}}}` if that is what you mean",
            ))
        }
    };
    // `max_docs` above all: ignored, it turned "delete at most one" into
    // deleting everything the query matched.
    if let Some(body) = raw.as_object() {
        refuse_unread_keys("_delete_by_query", body, &["query"])?;
    }
    let engine = state.engine.clone();
    let before = {
        let e = state.engine.clone();
        let i = index.clone();
        let q = query.clone();
        blocking(move || e.count(&i, &q)).await?
    };
    let refresh = wants_refresh(&params);
    blocking(move || {
        engine.apply(&index, WriteOp::DeleteByQuery { query })?;
        if refresh {
            engine.refresh(&index)?;
        }
        Ok(())
    })
    .await?;
    // The same field set `_reindex` already answers with. A typed client
    // deserialises this into a struct with all of them, and the ones left
    // out here are not optional in every client library.
    Ok(Json(json!({
        "took": 0, "timed_out": false, "deleted": before,
        "total": before, "failures": [],
        "batches": u64::from(before > 0), "version_conflicts": 0, "noops": 0,

        "retries": {"bulk": 0, "search": 0},
        "throttled_millis": 0, "requests_per_second": -1.0,
        "throttled_until_millis": 0

    })))
}

/// `POST /_search` -- a search across every index.
///
/// Elasticsearch searches all indices when none is named. Wagon searches one
/// index at a time, and quietly searching only the first would be a wrong
/// answer rather than a missing feature, so this says what to do instead.
pub async fn search_all(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let engine = state.engine.clone();
    let indices = blocking(move || engine.list_indices()).await?;
    Err(bad(format!(
        "Wagon searches one index at a time, so `/_search` across all of them is \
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
/// Wagon fixes a schema when the index is created: the field types decide how
/// documents were tokenised and stored, and nothing already written can be
/// reinterpreted under a new type. Elasticsearch allows new fields to be added,
/// and a client that relies on it would quietly index into fields that are not
/// searchable, so this refuses and names the way round it.
pub async fn put_mapping(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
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
    //
    // The schema alone, for the reason the write path asks for the schema
    // alone: adding a field needs to know the fields, not how many documents
    // there are, and a node holding some of an index's shards cannot count
    // the rest.
    let engine = state.engine.clone();
    let target = index.clone();
    let existing = blocking(move || engine.schema_of(&target)).await?;

    // The id field is the one the index already has: a mapping update adds
    // fields, it does not choose a new key for documents already written.
    let translated = wagon_schema::opensearch::translate(&index, &existing.id_field, &raw)
        .map_err(|e| bad(format!("cannot translate the mapping: {e}")))?;

    // What is already written means the old thing, and rereading it under a new
    // type would be a guess. Saying `acknowledged` to that and keeping the old
    // type is worse, because the caller goes on as if it had changed.
    for new in &translated.schema.fields {
        let Some(old) = existing.fields.iter().find(|e| e.name == new.name) else {
            continue;
        };
        use wagon_core::schema::FieldType;
        let kind = std::mem::discriminant::<FieldType>;
        // An analyzer that the translation had to replace is in its notes, and
        // `standard` may only mean that none was named.
        let exact = !translated
            .approximations
            .iter()
            .any(|a| a.field == new.name);
        let differs = kind(&old.ftype) != kind(&new.ftype)
            || match (&old.ftype, &new.ftype) {
                (FieldType::Text { analyzer: old, .. }, FieldType::Text { analyzer: new, .. }) => {
                    exact && new != "standard" && old != new
                }
                (
                    FieldType::DenseVector { dims: old, .. },
                    FieldType::DenseVector { dims: new, .. },
                ) => old != new,
                _ => false,
            };
        if new.name != existing.id_field && differs {
            return Err(bad(format!(
                "field `{}` is {:?} in `{index}` and a field keeps its type. Create an \
                 index with the new mapping and `_reindex` into it",
                old.name, old.ftype
            )));
        }
    }

    let additions: Vec<_> = translated
        .schema
        .fields
        .into_iter()
        .filter(|f| !existing.fields.iter().any(|e| e.name == f.name))
        .collect();

    if !additions.is_empty() {
        crate::replicate::add_fields(&state, &headers, &index, additions, false).await?;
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
        out["wagon_notes"] = json!(notes);
    }
    Ok(Json(out))
}

/// `PUT /{index}/_settings`
///
/// Every setting Elasticsearch takes here is about shards, replicas, refresh
/// intervals or allocation. Wagon is one machine that refreshes when asked, so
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
                "`{name}`: Wagon has no {} setting. It runs on one machine with one \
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

/// `POST /{index}/_update/{id}` -- merge `doc` into the document that is there.
///
/// This route used to be wired straight to [`put_doc`], which indexes whatever
/// body it is given. An Elasticsearch partial update sends `{"doc": {...}}`, so
/// the body was read as a document with one field named `doc` holding an
/// object, and the caller got a 400 explaining that Wagon has no nested
/// documents and offering to let them declare a field called `doc` -- advice
/// about the update verb itself, which no amount of following could fix.
pub async fn update_doc(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((name, id)): Path<(String, String)>,
    params: UrlQuery<RefreshParams>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    let whole: Value = serde_json::from_slice(&body)?;
    if whole.get("script").is_some() {
        return Err(bad(
            "Wagon has no scripted updates, so `script` is not accepted here. \
             Send the fields to change under `doc`",
        ));
    }
    let doc = whole.get("doc").cloned().ok_or_else(|| {
        bad("an `_update` needs the fields to change under `doc`, as `{\"doc\": {...}}`")
    })?;
    let doc_as_upsert = whole
        .get("doc_as_upsert")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let upsert = whole.get("upsert").cloned();
    let index = state.aliases.resolve_one(&name)?;
    let refresh = params.refresh()?;
    let (if_seq_no, if_primary_term) = match params.precondition(&id)? {
        Some(seq) => (Some(seq), Some(PRIMARY_TERM)),
        None => (None, None),
    };
    let op = wagon_es::bulk::BulkOp {
        action: wagon_es::bulk::Action::Update,
        index: Some(index.clone()),
        id: Some(id.clone()),
        doc: Some(doc),
        doc_as_upsert,
        upsert,
        if_seq_no,
        if_primary_term,
    };
    let raw = query.as_deref();
    let ack = match write_one(&state, &headers, &index, &op, "_update", raw, body).await? {
        Written::Here(_, ack) => ack,
        Written::There(theirs) => return Ok(theirs),
    };
    super::settle(&state, &index, ack.offset, refresh).await?;
    Ok(written(&name, &id, &ack))
}

/// `PUT|POST /{index}/_create/{id}` -- index only if the id is free.
///
/// The single-document form of the bulk `create` action. Elasticsearch clients
/// reach for it as the idempotent insert, and it was not routed at all, so it
/// answered `no such route` while `_doc/{id}` beside it worked.
pub async fn create_doc(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((name, id)): Path<(String, String)>,
    params: UrlQuery<RefreshParams>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    let doc: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let refresh = params.refresh()?;
    // `_create` is its own precondition, so there is nothing for one of
    // these to add; `precondition` refuses the pair rather than ignore it.
    let _ = params.precondition(&id)?;
    let op = wagon_es::bulk::BulkOp {
        action: wagon_es::bulk::Action::Create,
        index: Some(index.clone()),
        id: Some(id.clone()),
        doc: Some(doc),
        doc_as_upsert: false,
        upsert: None,
        if_seq_no: params.if_seq_no,
        if_primary_term: params.if_primary_term,
    };

    let raw = query.as_deref();
    let ack = match write_one(&state, &headers, &index, &op, "_create", raw, body).await {
        Ok(Written::Here(_, ack)) => ack,
        Ok(Written::There(theirs)) => return Ok(theirs),
        // Reported here rather than left to the generic envelope, which would
        // call a document that already exists an existing *index*.
        Err(e) => {
            let kind = create_error_type(crate::error::error_type(&e.0));
            let status = e.status();
            return Ok((
                status,
                Json(wagon_es::response::error(
                    status.as_u16(),
                    kind,
                    &e.0.to_string(),
                )),
            )
                .into_response());
        }
    };
    super::settle(&state, &index, ack.offset, refresh).await?;
    // A create that happened is 201, as Elasticsearch answers it.
    Ok((
        StatusCode::CREATED,
        Json(doc_write_response(&name, &id, &ack, "created")),
    )
        .into_response())
}

/// `POST /{index}/_doc` -- index a document and let the server pick the id.
pub async fn post_doc(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
    params: UrlQuery<RefreshParams>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    let doc: Value = serde_json::from_slice(&body)?;
    let index = state.aliases.resolve_one(&name)?;
    let refresh = params.refresh()?;
    params.no_external_versioning()?;
    // A conditional write has to name the document it is guarding, and this
    // is the route where the server picks the id. `PUT _doc/{id}` is where
    // the pair belongs; accepting it here would be a guard with nothing to
    // bind to.
    if params.if_seq_no.is_some() || params.if_primary_term.is_some() {
        return Err(bad(
            "`if_seq_no` needs an id to guard: send it to `PUT /{index}/_doc/{id}`, \
             not to the route that lets the server pick the id",
        ));
    }
    let op = wagon_es::bulk::BulkOp {
        action: wagon_es::bulk::Action::Index,
        index: Some(index.clone()),
        id: None,
        doc: Some(doc),
        doc_as_upsert: false,
        upsert: None,
        if_seq_no: None,
        if_primary_term: None,
    };
    // The id comes back in the answer, which is what makes the document one
    // the caller can ask for again.
    let raw = query.as_deref();
    let (id, ack) = match write_one(&state, &headers, &index, &op, "_doc", raw, body).await? {
        Written::Here(id, ack) => (id, ack),
        Written::There(theirs) => return Ok(theirs),
    };
    super::settle(&state, &index, ack.offset, refresh).await?;
    Ok(written(&name, &id, &ack))
}

/// Rewrite error bodies on the Elasticsearch surface into Elasticsearch's shape.
///
/// Wagon answers an error with `{"error": {"type": ..., "message": ...}}`. Every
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
            // The version endpoint is `/v1` exactly, with no trailing slash,
            // so the prefix above does not cover it. It is as native as the
            // rest of `/v1`, and a 429 on it should not come back dressed as
            // an Elasticsearch exception.
            || p == "/v1"
            || p == "/healthz"
            || p == "/readyz"
            || p == "/metrics"
            || p == "/openapi.yaml"
    };
    // What "already exists" there is the document and not the index.
    let about_a_document = ["/_doc/", "/_update/"]
        .iter()
        .any(|part| req.uri().path().contains(part));
    let resp = next.run(req).await;
    if is_native || resp.status().is_success() || resp.status().is_redirection() {
        return resp;
    }
    // Not every non-2xx from an Elasticsearch endpoint is an error. A `GET
    // /{index}/_doc/{id}` for a document that is not there answers 404 with
    // `{"found": false}`, and that is the documented response every official
    // client reads -- `found` is how they tell absent from broken. Rewriting
    // it into an error envelope dropped the `found` key entirely and labelled
    // it `illegal_argument_exception` with the reason "Not Found", so a client
    // asking whether a document exists was told it had sent a bad request.
    //
    // A body that already carries `found` or `result` is such a response, and
    // is passed through as it is. One carrying `error` is an error and still
    // goes through the envelope below.
    let resp = {
        let (parts, body) = resp.into_parts();
        let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
            Ok(b) => b,
            Err(_) => {
                return (
                    parts.status,
                    Json(wagon_es::response::error(
                        parts.status.as_u16(),
                        "internal_error",
                        "the error body could not be read",
                    )),
                )
                    .into_response()
            }
        };
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) {
            if !map.contains_key("error")
                && (map.contains_key("found") || map.contains_key("result"))
            {
                return (parts.status, Json(Value::Object(map))).into_response();
            }
        }
        Response::from_parts(parts, axum::body::Body::from(bytes))
    };

    let (parts, body) = resp.into_parts();
    let status = parts.status;
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        // The body could not be read back. Returning the original status with an
        // empty body is worse than saying what happened.
        Err(_) => {
            return (
                status,
                Json(wagon_es::response::error(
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
            // `es_error_type` maps a *Wagon* error name. A handler that has
            // already produced an Elasticsearch one -- `_create/{id}` does,
            // because only it knows a document that exists is a version
            // conflict rather than an existing index -- must not be mapped a
            // second time: no ES name is a Wagon name, so the second pass sent
            // every one of them to the `illegal_argument_exception` catch-all
            // and threw the handler's answer away.
            let kind = if kind.ends_with("_exception") {
                kind
            } else if about_a_document {
                create_error_type(&kind).to_string()
            } else {
                es_error_type(&kind).to_string()
            };
            (kind, reason)
        }
        // Not our envelope at all -- a body from somewhere else, or empty.
        Err(_) => (
            es_error_type("").to_string(),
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
        Json(wagon_es::response::error(status.as_u16(), &kind, &reason)),
    )
        .into_response()
}

/// Wagon's error names in Elasticsearch's vocabulary.
///
/// Clients branch on these. `index_not_found_exception` in particular is how a
/// client tells "this index has not been created yet", which it recovers from by
/// creating it, apart from "your request was wrong", which it must not retry.
/// The ES error type for a failed document *create*.
///
/// `already_exists` is `resource_already_exists_exception` when the thing that
/// exists is an index. When it is a document -- which is what a `create` is
/// about -- Elasticsearch calls it a version conflict, and that is what a
/// client catches to tell "someone else got there first" from "this request is
/// wrong". Shared by the bulk `create` action and `PUT /{index}/_create/{id}`
/// so the two cannot drift.
fn create_error_type(wagon_type: &str) -> &'static str {
    if wagon_type == "already_exists" {
        "version_conflict_engine_exception"
    } else {
        es_error_type(wagon_type)
    }
}

fn es_error_type(wagon_type: &str) -> &'static str {
    match wagon_type {
        "index_not_found" => "index_not_found_exception",
        // A path that matched no handler at all. Deliberately not
        // `index_not_found_exception`: a client that sees that one creates the
        // index and tries again, which would turn a misspelt endpoint into a
        // silent loop.
        "not_found" => "resource_not_found_exception",
        "doc_not_found" => "document_missing_exception",
        // A named query the server does not hold. Not
        // `document_missing_exception`: the thing that is missing is a
        // stored query, and a client that reads this as a missing document
        // will go looking in the wrong place.
        "query_not_found" => "resource_not_found_exception",
        // This node was the leader for the shard and is not any more, so
        // the write was refused and must be retried against whoever is.
        // Elasticsearch's nearest equivalent is the one it raises when a
        // primary moves out from under a request in flight.
        "not_leader" => "primary_shard_not_active_exception",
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
