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
    run_search_from(state, req, None, None, Scatter::default()).await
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
    // The caller's credentials, sent on with anything this node forwards or
    // scatters, so a peer authorizes the identity that asked rather than
    // trusting the node that relayed it.
    authorization: Option<String>,
    opts: Scatter,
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
            .forward(
                &url,
                &path,
                None,
                body.into(),
                "application/json",
                authorization.as_deref(),
            )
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

    // No routing key, and the index's shards are not all here: ask the other
    // nodes and merge. A forwarded request is never scattered -- the node
    // that sent it is the coordinator, and two coordinators for one search
    // would ask every node twice.
    if forwarded_by.is_none() && state.engine.is_distributed(&req.index) {
        let response = scatter(state, &req, authorization.as_deref(), opts).await?;
        obs::record_search(&req.index, response.took_ms, response.timed_out);
        return Ok(Json(response));
    }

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
    let scatter = params.scatter()?;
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
    let auth = crate::forward::Peers::authorization(&headers);
    run_search_from(&state, req, from, auth, scatter).await
}

/// Query parameters the native search route accepts.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchParams {
    /// Which shard to ask. See `IndexSchema::routing_field`.
    #[serde(default)]
    pub routing: Option<String>,
    /// `dfs_query_then_fetch` (the default) or `query_then_fetch`.
    /// Elasticsearch's names, and the same meaning.
    #[serde(default)]
    pub search_type: Option<String>,
    /// Whether to answer from the nodes that replied when one did not.
    /// Elasticsearch defaults this to true; Kaus defaults it to false.
    #[serde(default)]
    pub allow_partial_search_results: Option<bool>,
}

impl SearchParams {
    fn scatter(&self) -> ApiResult<Scatter> {
        let global_idf = match self.search_type.as_deref() {
            None | Some("dfs_query_then_fetch") => true,
            Some("query_then_fetch") => false,
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "search_type {other:?} is not one Kaus knows. It is either                      `dfs_query_then_fetch`, which collects the term statistics of                      every node so the scores can be compared, or `query_then_fetch`,                      which skips that round trip and lets each node score against                      what it holds."
                )))
            }
        };
        Ok(Scatter {
            global_idf,
            allow_partial: self.allow_partial_search_results.unwrap_or(false),
        })
    }
}

/// How a search that spans nodes should behave.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scatter {
    /// Collect the cluster's term statistics first, so every node scores
    /// against the same numbers. One extra round trip. See
    /// [`kaus_core::stats`].
    pub global_idf: bool,
    /// Answer from the nodes that replied when one did not.
    ///
    /// False by default, which is the opposite of Elasticsearch. A search
    /// that quietly leaves out a node's documents returns a 200 with a
    /// plausible, wrong answer, and the caller has no way to tell. Refusing
    /// is visible, and visible is recoverable.
    pub allow_partial: bool,
}

impl Default for Scatter {
    fn default() -> Self {
        Scatter {
            global_idf: true,
            allow_partial: false,
        }
    }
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

// ----------------------------------------------------------- scatter ---

/// Run one search across every node holding a shard of the index.
///
/// Two round trips by default. The first asks each node for the document
/// frequencies of the query's terms; those are summed and handed back in the
/// second, so every node scores against the whole cluster's numbers and the
/// hits can be merged by score. `search_type=query_then_fetch` skips the
/// first trip and accepts Elasticsearch's answer instead -- see
/// [`kaus_core::stats`] for what that answer gets wrong.
async fn scatter(
    state: &AppState,
    req: &SearchRequest,
    authorization: Option<&str>,
    opts: Scatter,
) -> ApiResult<SearchResponse> {
    let started = Instant::now();
    let peers = state.engine.peers_holding(&req.index)?;
    let (_, budget) = search_deadline(state, req.timeout_ms);
    let deadline = Instant::now() + budget;

    // Phase one: the statistics, if the caller wants comparable scores.
    let stats = if opts.global_idf {
        let engine = state.engine.clone();
        let mine = {
            let req = req.clone();
            let index = req.index.clone();
            blocking(move || engine.local_term_stats(&index, &req)).await?
        };
        let path = format!("/_internal/{}/_term_stats", req.index);
        let body = encode(req)?;
        let answers = ask_each(state, &peers, &path, body, authorization).await;

        let mut total = mine;
        for (url, answer) in answers {
            match answer {
                Ok(bytes) => {
                    let part: kaus_core::stats::ClusterStats = decode(&url, &bytes)?;
                    total.merge(&part);
                }
                Err(e) => {
                    if !opts.allow_partial {
                        return Err(unreachable_node(&url, &e));
                    }
                    // Statistics short by a node are worse than no collected
                    // statistics at all: they are the wrong numbers rather
                    // than merely local ones, and nothing downstream could
                    // tell. Drop the lot and let every node score against
                    // its own, which is at least a thing with a name.
                    tracing::warn!(
                        peer = %url,
                        error = %e,
                        "could not collect term statistics; scoring each node against its own"
                    );
                    return scatter_phase_two(
                        state,
                        req,
                        None,
                        &peers,
                        deadline,
                        started,
                        authorization,
                        opts,
                    )
                    .await;
                }
            }
        }
        Some(total)
    } else {
        None
    };

    scatter_phase_two(
        state,
        req,
        stats.as_ref(),
        &peers,
        deadline,
        started,
        authorization,
        opts,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn scatter_phase_two(
    state: &AppState,
    req: &SearchRequest,
    stats: Option<&kaus_core::stats::ClusterStats>,
    peers: &[String],
    deadline: Instant,
    started: Instant,
    authorization: Option<&str>,
    opts: Scatter,
) -> ApiResult<SearchResponse> {
    let body = encode(&crate::routes::internal::ShardSearch {
        req: req.clone(),
        stats: stats.cloned(),
    })?;
    let path = format!("/_internal/{}/_shard_search", req.index);

    // This node's own shards and every peer's, all in flight together.
    let mine = {
        let engine = state.engine.clone();
        let req = req.clone();
        let stats = stats.cloned();
        blocking(move || engine.search_local(&req, stats.as_ref(), Some(deadline)))
    };
    let theirs = ask_each(state, peers, &path, body, authorization);
    let (mine, theirs) = tokio::join!(mine, theirs);

    let mut response = mine?;
    let mut partial = Vec::new();
    for (url, answer) in theirs {
        match answer {
            Ok(bytes) => {
                let part: SearchResponse = decode(&url, &bytes)?;
                response.total += part.total;
                response.timed_out |= part.timed_out;
                response.hits.extend(part.hits);
            }
            Err(e) => {
                if !opts.allow_partial {
                    return Err(unreachable_node(&url, &e));
                }
                partial.push(url);
            }
        }
    }
    if !partial.is_empty() {
        tracing::warn!(
            nodes = ?partial,
            "answering a search without these nodes because allow_partial_search_results was set"
        );
        // The caller asked for this, and the one thing worse than a partial
        // answer is a partial answer that looks complete.
        response.timed_out = true;
    }

    // Comparable because every node used the same statistics -- or, with
    // `query_then_fetch`, not comparable, which is what that asked for. The
    // id breaks ties so two runs over the same data agree; float equality
    // across nodes would not.
    response.hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    response.hits = response
        .hits
        .into_iter()
        .skip(req.from)
        .take(req.size)
        .collect();
    response.took_ms = started.elapsed().as_millis() as u64;
    Ok(response)
}

/// Send the same body to every peer at once, and label each answer with the
/// node it came from.
async fn ask_each(
    state: &AppState,
    peers: &[String],
    path: &str,
    body: Vec<u8>,
    authorization: Option<&str>,
) -> Vec<(String, Result<axum::body::Bytes, String>)> {
    let sends = peers.iter().map(|url| {
        let peers = state.peers.clone();
        let (url, path) = (url.clone(), path.to_string());
        let body = axum::body::Bytes::from(body.clone());
        let auth = authorization.map(ToString::to_string);
        async move {
            let sent = peers
                .forward(&url, &path, None, body, "application/json", auth.as_deref())
                .await;
            let answer = match sent {
                Err(e) => Err(e),
                Ok((status, bytes)) if status.is_success() => Ok(bytes),
                Ok((status, bytes)) => Err(format!(
                    "answered {status}: {}",
                    String::from_utf8_lossy(&bytes)
                )),
            };
            (url, answer)
        }
    });
    futures::future::join_all(sends).await
}

fn encode<T: serde::Serialize>(value: &T) -> ApiResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| {
        ApiError::from(KausError::Internal(format!(
            "a request that was parsed could not be re-encoded to send to a peer: {e}"
        )))
    })
}

fn decode<T: serde::de::DeserializeOwned>(url: &str, bytes: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        ApiError::from(KausError::Internal(format!(
            "the node at {url} answered with something this node could not read: {e}"
        )))
    })
}

/// Refusing is the default, and the error says how to choose otherwise.
///
/// Elasticsearch would have returned 200 here with the reachable nodes'
/// hits and a count of failed shards somewhere in the response body, which
/// almost nothing reads. A search missing a node's documents is not a slower
/// search, it is a different answer, and the caller cannot tell.
fn unreachable_node(url: &str, why: &str) -> ApiError {
    ApiError::from(KausError::Internal(format!(
        "this search needs every node holding a shard of the index, and {url} could          not be reached: {why}. The answer would have been missing that node's          documents without saying so. Pass `allow_partial_search_results=true` to          accept an incomplete answer, which is then marked `timed_out`."
    )))
}
