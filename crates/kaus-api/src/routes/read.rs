//! Reads: search, count, analyze, explain and the document-store endpoints.

use super::{blocking, parse_json, search_deadline, AppState};
use crate::engine::{AnalyzeRequest, AnalyzeResponse, ExplainRequest, ExplainResponse, StoredDoc};
use crate::error::{ApiError, ApiResult};
use crate::obs;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::Json;
use kaus_core::query::Query as KQuery;
use kaus_core::search::{SearchRequest, SearchResponse};
use kaus_core::{DocId, KausError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The body carries a whole `SearchRequest`; `index` may be left out and is then
/// filled from the path. If it is present it must agree with the path.
fn request_from(index: &str, body: &[u8]) -> ApiResult<SearchRequest> {
    let mut raw: serde_json::Value = parse_json(body)?;
    let obj = raw
        .as_object_mut()
        .ok_or_else(|| ApiError::bad_request("search request must be a JSON object"))?;
    match obj.get("index") {
        None => {
            obj.insert("index".into(), serde_json::Value::String(index.to_string()));
        }
        Some(serde_json::Value::String(n)) if n == index => {}
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "request index {other} does not match path {index:?}"
            )))
        }
    }
    serde_json::from_value(raw).map_err(|e| ApiError::bad_request(format!("search request: {e}")))
}

/// Run a search under a deadline.
///
/// `SearchRequest::timeout_ms` is passed to the engine, which stops collecting
/// at the deadline and sets `timed_out`. The outer timeout is a backstop for an
/// engine that overruns: the caller still gets a 200 with `timed_out: true` and
/// whatever was collected, which is how callers of other engines expect a search
/// timeout to behave.
pub(crate) async fn run_search(
    state: &AppState,
    req: SearchRequest,
) -> ApiResult<Json<SearchResponse>> {
    run_search_from(state, req, None).await
}

/// [`run_search`], knowing whether another node sent this request here.
///
/// A search routed to a shard on another node is sent to that node and its
/// answer returned unchanged. `forwarded_by` is the node that sent it, when
/// one did: such a request is answered here or refused here, never passed on
/// again, so two nodes reading different placements fail visibly rather than
/// bouncing a request between them.
pub(crate) async fn run_search_from(
    state: &AppState,
    req: SearchRequest,
    forwarded_by: Option<String>,
) -> ApiResult<Json<SearchResponse>> {
    if let Some(url) = state
        .engine
        .route_to_peer(&req.index, req.routing.as_deref())?
    {
        if let Some(sender) = &forwarded_by {
            return Err(crate::error::ApiError::from(KausError::Internal(format!(
                "node `{sender}` forwarded a search for index `{}` here, and this node \
                 would forward it on again. The two are reading different placements \
                 for the index; one of them has a stale schema.",
                req.index
            ))));
        }
        let body = serde_json::to_vec(&req).map_err(|e| {
            crate::error::ApiError::from(KausError::Internal(format!(
                "a search request that was parsed could not be re-encoded to forward: {e}"
            )))
        })?;
        let path = format!("/v1/indices/{}/_search", req.index);
        let (status, bytes) = state
            .peers
            .forward(&url, &path, None, body.into(), "application/json")
            .await
            .map_err(|e| crate::error::ApiError::from(KausError::Internal(e)))?;
        if !status.is_success() {
            return Err(crate::error::ApiError::from_peer(status, &bytes));
        }
        let response: SearchResponse = serde_json::from_slice(&bytes).map_err(|e| {
            crate::error::ApiError::from(KausError::Internal(format!(
                "the node at {url} answered this search with something that is not a \
                 search response: {e}"
            )))
        })?;
        obs::record_search(&req.index, response.took_ms, response.timed_out);
        return Ok(Json(response));
    }

    // Checked before anything is allocated on its behalf. A deadline ends a
    // request; it does not give back the memory an oversized one already took.
    state.limits.check(&req)?;

    let index = req.index.clone();
    let (ms, budget) = search_deadline(state, req.timeout_ms);
    let deadline = Instant::now() + budget;
    let engine = state.engine.clone();
    let work = blocking(move || engine.search(&req, Some(deadline)));

    let response = match tokio::time::timeout(budget + Duration::from_millis(100), work).await {
        Ok(result) => result?,
        Err(_) => SearchResponse {
            took_ms: ms,
            total: 0,
            timed_out: true,
            hits: Vec::new(),
            aggs: BTreeMap::new(),
            cursor: None,
        },
    };
    obs::record_search(&index, response.took_ms, response.timed_out);
    Ok(Json(response))
}

/// `POST /v1/indices/{index}/_search`.
pub async fn search(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<SearchParams>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> ApiResult<Json<SearchResponse>> {
    let mut req = request_from(&index, &body)?;
    // `?routing=` as well as a `routing` in the body, because that is where
    // OpenSearch puts it and because a routing key in the URL is what lets a
    // proxy or a client library set one without rewriting the query.
    match (&req.routing, params.routing) {
        (_, None) => {}
        (None, Some(key)) => req.routing = Some(key),
        (Some(body_key), Some(query_key)) if *body_key == query_key => {}
        (Some(body_key), Some(query_key)) => {
            return Err(ApiError::bad_request(format!(
                "the request body routes on {body_key:?} and the URL on {query_key:?}. \
                 They decide which shard answers, so a search cannot carry both."
            )))
        }
    }
    let from = crate::forward::Peers::already_forwarded(&headers);
    run_search_from(&state, req, from).await
}

/// Query parameters the native search route accepts.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchParams {
    /// Which shard to ask. See `IndexSchema::routing_field`.
    #[serde(default)]
    pub routing: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CountBody {
    #[serde(default = "match_all")]
    pub query: KQuery,
}

fn match_all() -> KQuery {
    KQuery::MatchAll
}

#[derive(Debug, Serialize)]
pub struct CountResponse {
    pub index: String,
    pub count: usize,
}

/// `POST /v1/indices/{index}/_count`.
pub async fn count(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Json<CountResponse>> {
    let CountBody { query } = parse_json(&body)?;
    let engine = state.engine.clone();
    let idx = index.clone();
    state.limits.check_query(&query)?;
    let count = blocking(move || engine.count(&idx, &query)).await?;
    Ok(Json(CountResponse { index, count }))
}

/// `POST /v1/indices/{index}/_analyze` — what the analyzer does to this text.
pub async fn analyze(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Json<AnalyzeResponse>> {
    let req: AnalyzeRequest = parse_json(&body)?;
    if req.text.is_empty() {
        return Err(ApiError::bad_request("analyze needs `text`"));
    }
    let engine = state.engine.clone();
    let out = blocking(move || engine.analyze(&index, &req)).await?;
    Ok(Json(out))
}

/// `POST /v1/indices/{index}/_explain` — why this document scored what it did.
pub async fn explain(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Json<ExplainResponse>> {
    let req: ExplainRequest = parse_json(&body)?;
    let engine = state.engine.clone();
    let out = blocking(move || engine.explain(&index, &req)).await?;
    Ok(Json(out))
}

#[derive(Debug, Serialize)]
pub struct GetDocResponse {
    pub index: String,
    pub id: DocId,
    pub found: bool,
    pub version: u64,
    pub source: serde_json::Value,
}

/// `GET /v1/indices/{index}/_doc/{id}` — document-store read, immediately
/// consistent: it does not wait for a commit.
pub async fn get_doc(
    State(state): State<AppState>,
    Path((index, id)): Path<(String, String)>,
) -> ApiResult<Json<GetDocResponse>> {
    let engine = state.engine.clone();
    let idx = index.clone();
    let key = id.clone();
    let found = blocking(move || engine.doc_get(&idx, &key)).await?;
    match found {
        Some(StoredDoc {
            version, source, ..
        }) => Ok(Json(GetDocResponse {
            index,
            id,
            found: true,
            version,
            source,
        })),
        None => Err(ApiError(KausError::DocNotFound(id))),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MgetBody {
    pub ids: Vec<DocId>,
}

#[derive(Debug, Serialize)]
pub struct MgetItem {
    pub id: DocId,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct MgetResponse {
    pub docs: Vec<MgetItem>,
}

/// `POST /v1/indices/{index}/_mget`. Missing ids come back as `found: false`
/// rather than failing the batch.
pub async fn mget(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Json<MgetResponse>> {
    let MgetBody { ids } = parse_json(&body)?;
    if ids.is_empty() {
        return Err(ApiError::bad_request("mget needs at least one id"));
    }
    let engine = state.engine.clone();
    let wanted = ids.clone();
    let found = blocking(move || engine.doc_mget(&index, &wanted)).await?;
    Ok(Json(MgetResponse {
        docs: ids
            .into_iter()
            .zip(found)
            .map(|(id, rec)| match rec {
                Some(d) => MgetItem {
                    id,
                    found: true,
                    version: Some(d.version),
                    source: Some(d.source),
                },
                None => MgetItem {
                    id,
                    found: false,
                    version: None,
                    source: None,
                },
            })
            .collect(),
    }))
}
