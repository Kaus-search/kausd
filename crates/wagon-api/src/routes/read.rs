//! Reads: search, count, analyze, explain and the document-store endpoints.

use super::{blocking, parse_json, relay, search_deadline, AppState};
use crate::engine::{
    AnalyzeRequest, AnalyzeResponse, ExplainRequest, ExplainResponse, LocalSearch, StoredDoc,
};
use crate::error::{ApiError, ApiResult};
use crate::obs;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use wagon_core::query::Query as KQuery;
use wagon_core::search::{SearchRequest, SearchResponse};
use wagon_core::suggest::{Suggested, TermSuggest};
use wagon_core::{DocId, WagonError};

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
    headers: &axum::http::HeaderMap,
) -> ApiResult<Json<SearchResponse>> {
    let from = crate::forward::Peers::already_forwarded(headers);
    let auth = crate::forward::Peers::authorization(headers);
    run_search_from(state, req, from, auth, Scatter::default()).await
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
    // `post_filter` narrows the hits and not the aggregations, which is two
    // searches wherever both are asked for. Splitting here means every path
    // below -- forwarded, scattered, local -- needs to know nothing about it.
    let (hits, aggs) = req.split_post_filter();
    let Some(aggs) = aggs else {
        return search_once(state, hits, forwarded_by, authorization, opts).await;
    };
    let (hits, aggs) = tokio::try_join!(
        search_once(
            state,
            hits,
            forwarded_by.clone(),
            authorization.clone(),
            opts
        ),
        search_once(state, aggs, forwarded_by, authorization, opts),
    )?;
    let mut response = hits.0;
    response.timed_out |= aggs.0.timed_out;
    response.took_ms = response.took_ms.max(aggs.0.took_ms);
    response.aggs = aggs.0.aggs;
    Ok(Json(response))
}

/// One search without a `post_filter`; see [`run_search_from`].
async fn search_once(
    state: &AppState,
    req: SearchRequest,
    forwarded_by: Option<String>,
    authorization: Option<String>,
    opts: Scatter,
) -> ApiResult<Json<SearchResponse>> {
    let started = Instant::now();
    if let Some(sender) = &forwarded_by {
        let elsewhere = state
            .engine
            .route_to_peer(&req.index, req.routing.as_deref())?;
        if elsewhere.is_some() {
            return Err(crate::error::ApiError::from(WagonError::Internal(format!(
                "node `{sender}` forwarded a search for index `{}` here, and this node \
                 would forward it on again. The two are reading different placements \
                 for the index; one of them has a stale schema.",
                req.index
            ))));
        }
    }
    let readers = match req.routing.as_deref() {
        Some(key) if forwarded_by.is_none() => state.engine.readers_of(&req.index, key)?,
        _ => vec![None],
    };
    if readers.first().is_some_and(Option::is_some) {
        let body = serde_json::to_vec(&req).map_err(|e| {
            crate::error::ApiError::from(WagonError::Internal(format!(
                "a search request that was parsed could not be re-encoded to forward: {e}"
            )))
        })?;
        let path = format!("/v1/indices/{}/_search", req.index);
        let body = Bytes::from(body);
        let answer = relay::first_answer(&readers, |url| {
            state.peers.forward(
                url,
                &path,
                None,
                body.clone(),
                "application/json",
                authorization.as_deref(),
            )
        });
        // Otherwise it is a copy here that is to answer, below.
        if let Some((status, bytes)) = answer.await? {
            if !status.is_success() {
                return Err(crate::error::ApiError::from_peer(status, &bytes));
            }
            let response: SearchResponse = serde_json::from_slice(&bytes).map_err(|e| {
                crate::error::ApiError::from(WagonError::Internal(format!(
                    "another node answered this search with something that is not a \
                     search response: {e}"
                )))
            })?;
            obs::record_search(&req.index, started.elapsed(), response.timed_out);
            return Ok(Json(response));
        }
    }

    // Checked before anything is allocated on its behalf. A deadline ends a
    // request; it does not give back the memory an oversized one already took.
    state.limits.check(&req)?;

    // No routing key, and the index's shards are not all here: ask the other
    // nodes and merge. A forwarded request is never scattered -- the node
    // that sent it is the coordinator, and two coordinators for one search
    // would ask every node twice.
    //
    // A search that *does* carry a routing key and got this far is one whose
    // shard is on this node, so it is answered here and the other nodes are
    // left out of it. Scattering it anyway would have made every search in
    // the cluster fail whenever any node was down.
    if forwarded_by.is_none()
        && state
            .engine
            .must_scatter(&req.index, req.routing.as_deref())
    {
        let response = scatter(state, &req, authorization.as_deref(), opts).await?;
        obs::record_search(&req.index, started.elapsed(), response.timed_out);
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
    obs::record_search(&index, started.elapsed(), response.timed_out);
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
    /// Elasticsearch defaults this to true; Wagon defaults it to false.
    #[serde(default)]
    pub allow_partial_search_results: Option<bool>,
}

impl SearchParams {
    fn scatter(&self) -> ApiResult<Scatter> {
        scatter_from(
            self.search_type.as_deref(),
            self.allow_partial_search_results
                .map(|b| if b { "true" } else { "false" }),
        )
    }
}

/// The two scatter options, from however they were written down.
///
/// Shared with the Elasticsearch-compatible route, which reads its query
/// string into a map of strings rather than a typed struct. One function so
/// the two surfaces cannot drift into disagreeing about what the default
/// is, which is the kind of difference nobody finds until the scores do not
/// match.
pub(crate) fn scatter_from(
    search_type: Option<&str>,
    allow_partial: Option<&str>,
) -> ApiResult<Scatter> {
    let global_idf = match search_type {
        None | Some("dfs_query_then_fetch") => true,
        Some("query_then_fetch") => false,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "search_type {other:?} is not one Wagon knows. It is either \
                 `dfs_query_then_fetch`, which collects the term statistics of \
                 every node so the scores can be compared, or `query_then_fetch`, \
                 which skips that round trip and lets each node score against \
                 what it holds."
            )))
        }
    };
    let allow_partial = match allow_partial {
        None | Some("false") => false,
        Some("true") | Some("") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "allow_partial_search_results must be true or false, not {other:?}"
            )))
        }
    };
    Ok(Scatter {
        global_idf,
        allow_partial,
    })
}

/// How a search that spans nodes should behave.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scatter {
    /// Collect the cluster's term statistics first, so every node scores
    /// against the same numbers. One extra round trip. See
    /// [`wagon_core::stats`].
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
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> ApiResult<Json<CountResponse>> {
    let CountBody { query } = parse_json(&body)?;
    let count = run_count(&state, &index, query, &headers).await?;
    Ok(Json(CountResponse { index, count }))
}

/// Count a query's matches, asking the other nodes when they hold shards of
/// the index. Shared by the native and the Elasticsearch-compatible routes.
pub(crate) async fn run_count(
    state: &AppState,
    index: &str,
    query: KQuery,
    headers: &axum::http::HeaderMap,
) -> ApiResult<usize> {
    state.limits.check_query(&query)?;
    if crate::forward::Peers::already_forwarded(headers).is_none()
        && state.engine.must_scatter(index, None)
    {
        // A search for no hits: the total is the count, and summing it is
        // what the scatter already does. The round trip that makes scores
        // comparable is only worth making if a score decides what matches.
        let req = SearchRequest {
            size: 0,
            track_total_hits: true,
            ..SearchRequest::new(index, query)
        };
        let opts = Scatter {
            global_idf: req.query.matches_by_score(),
            allow_partial: false,
        };
        let auth = crate::forward::Peers::authorization(headers);
        let found = scatter(state, &req, auth.as_deref(), opts).await?;
        if found.timed_out {
            return Err(ApiError::from(WagonError::Timeout(found.took_ms)));
        }
        return Ok(found.total);
    }
    let engine = state.engine.clone();
    let index = index.to_string();
    blocking(move || engine.count(&index, &query)).await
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

/// `POST /v1/indices/{index}/_suggest`: terms the index holds that are close to
/// the words of a text. The body is suggesters by name, and so is the answer.
pub async fn suggest(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> ApiResult<Json<BTreeMap<String, Vec<Suggested>>>> {
    let specs: BTreeMap<String, TermSuggest> = parse_json(&body)?;
    Ok(Json(run_suggest(&state, &index, &specs, &headers).await?))
}

pub(crate) async fn run_suggest(
    state: &AppState,
    index: &str,
    specs: &BTreeMap<String, TermSuggest>,
    headers: &axum::http::HeaderMap,
) -> ApiResult<BTreeMap<String, Vec<Suggested>>> {
    state.limits.check_suggest(specs)?;
    let local = |shards: Option<Vec<usize>>| {
        let (engine, index, specs) = (state.engine.clone(), index.to_string(), specs.clone());
        blocking(move || engine.suggest_local(&index, &specs, shards.as_deref()))
    };
    let parts = if crate::forward::Peers::already_forwarded(headers).is_none()
        && state.engine.must_scatter(index, None)
    {
        let readers = state.engine.shard_readers(index)?;
        let auth = crate::forward::Peers::authorization(headers);
        let (mut parts, theirs, _) = gather(
            state,
            &readers,
            &format!("/_internal/{index}/_suggest"),
            &serde_json::json!({ "specs": specs }),
            auth.as_deref(),
            // A node left out would turn the words only it holds into
            // mistakes, so there is no partial answer to offer.
            false,
            |shards| local(Some(shards)),
        )
        .await?;
        for bytes in &theirs {
            parts.push(decode("a peer", bytes)?);
        }
        parts
    } else {
        vec![local(None).await?]
    };
    Ok(specs
        .iter()
        .map(|(name, spec)| {
            let found = parts.iter().filter_map(|p| p.get(name).cloned()).collect();
            (name.clone(), wagon_core::suggest::choose(spec, found))
        })
        .collect())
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
    headers: HeaderMap,
) -> ApiResult<Response> {
    let request = relay::Request {
        method: Method::GET,
        path: relay::path(&["v1", "indices", &index, "_doc", &id]),
        query: None,
        body: Bytes::new(),
    };
    if let Some(theirs) = relay::read(&state, &headers, &index, &id, request).await? {
        return Ok(theirs);
    }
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
        })
        .into_response()),
        None => Err(ApiError(WagonError::DocNotFound(id))),
    }
}

#[derive(Debug, Serialize)]
pub struct GetCountersResponse {
    pub index: String,
    pub id: DocId,
    /// Whether this document has a counter record at all. False with a
    /// non-empty `counters` is the ordinary case for a document nobody has
    /// counted yet: those values are the schema's defaults, which is what a
    /// query scoring the document would read.
    pub found: bool,
    pub counters: BTreeMap<String, wagon_core::Value>,
}

/// `GET /v1/indices/{index}/_counters/{id}` — read a document's counters.
///
/// Counters are written in place and never reindexed, which is the whole
/// point of them, and for a long time it also meant there was no way to read
/// one back: confirming a `_counters` write meant running a `script_score`
/// search or reading an `_explain` tree, both of which answer a different
/// question and cost a query to ask. This answers the question directly.
///
/// A document with no counter record is not a 404. The counter store cannot
/// tell "this id has never been counted" from "this id does not exist", and
/// answering 404 would assert the second when only the first is known. The
/// honest answer is the values a query would see -- the declared defaults --
/// with `found: false` beside them.
pub async fn get_counters(
    State(state): State<AppState>,
    Path((index, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let request = relay::Request {
        method: Method::GET,
        path: relay::path(&["v1", "indices", &index, "_counters", &id]),
        query: None,
        body: Bytes::new(),
    };
    if let Some(theirs) = relay::read(&state, &headers, &index, &id, request).await? {
        return Ok(theirs);
    }
    let engine = state.engine.clone();
    let idx = index.clone();
    let key = id.clone();
    let read = blocking(move || engine.counters_get(&idx, &key)).await?;
    Ok(Json(GetCountersResponse {
        index,
        id,
        found: read.found,
        counters: read.counters,
    })
    .into_response())
}

#[derive(Debug, Clone, Deserialize)]
pub struct MgetBody {
    pub ids: Vec<DocId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MgetItem {
    pub id: DocId,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// For the node that asked, which may be answering an `_mget` of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq_no: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MgetResponse {
    pub docs: Vec<MgetItem>,
}

/// `POST /v1/indices/{index}/_mget`. Missing ids come back as `found: false`
/// rather than failing the batch.
pub async fn mget(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<MgetResponse>> {
    let MgetBody { ids } = parse_json(&body)?;
    if ids.is_empty() {
        return Err(ApiError::bad_request("mget needs at least one id"));
    }
    let docs = docs_by_id(&state, &headers, &index, ids).await?;
    Ok(Json(MgetResponse { docs }))
}

/// The documents with these ids, in the order asked for, from whichever nodes
/// hold them.
///
/// One request per node and all of them at once. What a node that does not
/// answer was asked for is asked of the next copy, and when there is none the
/// whole read fails: an id reported as missing because its node was down is an
/// answer the caller would act on.
pub(crate) async fn docs_by_id(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    ids: Vec<DocId>,
) -> ApiResult<Vec<MgetItem>> {
    let readers = ids
        .iter()
        .map(|id| relay::readers(state, headers, index, id))
        .collect::<ApiResult<Vec<_>>>()?;
    let path = relay::path(&["v1", "indices", index, "_mget"]);
    let authorization = crate::forward::Peers::authorization(headers);
    let mut found: Vec<Option<MgetItem>> = ids.iter().map(|_| None).collect();
    // What the last node to fail a document said, for when no other is left.
    let mut why: Option<ApiError> = None;

    for turn in 0.. {
        let mut here: Vec<usize> = Vec::new();
        let mut away: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (slot, readers) in readers.iter().enumerate() {
            if found[slot].is_some() {
                continue;
            }
            match readers.get(turn) {
                Some(Some(url)) => away.entry(url).or_default().push(slot),
                Some(None) => here.push(slot),
                None => {
                    return Err(why.unwrap_or_else(|| {
                        ApiError(WagonError::Internal("no node holds this shard".into()))
                    }))
                }
            }
        }
        if here.is_empty() && away.is_empty() {
            break;
        }

        if !here.is_empty() {
            let engine = state.engine.clone();
            let wanted: Vec<DocId> = here.iter().map(|&slot| ids[slot].clone()).collect();
            let idx = index.to_string();
            let records = blocking(move || engine.doc_mget(&idx, &wanted)).await?;
            for (slot, record) in here.into_iter().zip(records) {
                found[slot] = Some(MgetItem {
                    id: ids[slot].clone(),
                    found: record.is_some(),
                    version: record.as_ref().map(|d| d.version),
                    seq_no: record.as_ref().map(|d| d.seq),
                    source: record.map(|d| d.source),
                });
            }
        }

        let sends = away.iter().map(|(url, slots)| {
            let wanted: Vec<&DocId> = slots.iter().map(|&slot| &ids[slot]).collect();
            let body = serde_json::json!({ "ids": wanted }).to_string();
            state.peers.forward(
                url,
                &path,
                None,
                body.into(),
                "application/json",
                authorization.as_deref(),
            )
        });
        let answers = futures::future::join_all(sends).await;
        for ((url, slots), answer) in away.iter().zip(answers) {
            let (status, bytes) = match answer {
                Ok((status, bytes)) if relay::answered(status) => (status, bytes),
                failed => {
                    let failed = match failed {
                        Ok((status, bytes)) => ApiError::from_peer(status, &bytes),
                        Err(e) => ApiError(WagonError::Internal(e)),
                    };
                    tracing::warn!(peer = %url, error = %failed.0,
                        "a node did not answer; trying the next copy");
                    why = Some(failed);
                    continue;
                }
            };
            if !status.is_success() {
                return Err(ApiError::from_peer(status, &bytes));
            }
            let theirs: MgetResponse = serde_json::from_slice(&bytes).map_err(|e| {
                WagonError::Internal(format!("the node at {url} did not answer a multi-get: {e}"))
            })?;
            if theirs.docs.len() != slots.len() {
                return Err(ApiError(WagonError::Internal(
                    "a node answered for fewer ids than it was asked".into(),
                )));
            }
            for (&slot, item) in slots.iter().zip(theirs.docs) {
                found[slot] = Some(item);
            }
        }
    }
    Ok(found.into_iter().flatten().collect())
}

// ----------------------------------------------------------- scatter ---

/// Who answers for which shards on one attempt.
#[derive(Debug, Default)]
struct Plan {
    /// Shards this node answers for itself.
    local: Vec<usize>,
    /// Shards each peer answers for, by base URL.
    remote: BTreeMap<String, Vec<usize>>,
}

/// Assign every shard still outstanding to its `attempt[shard]`-th copy.
///
/// Returns the shards that have run out of copies, which is the only way
/// this fails: every node holding one has been tried and none answered.
fn plan_shards(
    readers: &[Vec<Option<String>>],
    attempt: &[usize],
    done: &[bool],
) -> Result<Plan, Vec<usize>> {
    let mut plan = Plan::default();
    let mut exhausted = Vec::new();
    for (shard, candidates) in readers.iter().enumerate() {
        if done[shard] {
            continue;
        }
        match candidates.get(attempt[shard]) {
            None => exhausted.push(shard),
            Some(None) => plan.local.push(shard),
            Some(Some(url)) => plan.remote.entry(url.clone()).or_default().push(shard),
        }
    }
    if exhausted.is_empty() {
        Ok(plan)
    } else {
        Err(exhausted)
    }
}

/// One round of asking: every peer in the plan at once, each told exactly
/// which shards it answers for.
///
/// Returns what came back and which peers did not. The local part is the
/// caller's, because it does not go over a socket and the two phases do
/// different things with it.
async fn ask_peers(
    state: &AppState,
    plan: &Plan,
    path: &str,
    body: &serde_json::Value,
    authorization: Option<&str>,
) -> ApiResult<(Vec<(String, axum::body::Bytes)>, Vec<(String, String)>)> {
    let sends = plan.remote.iter().map(|(url, shards)| {
        let peers = state.peers.clone();
        let (url, path) = (url.clone(), path.to_string());
        let auth = authorization.map(ToString::to_string);
        let mut body = body.clone();
        body["shards"] = serde_json::json!(shards);
        async move {
            let bytes = match serde_json::to_vec(&body) {
                Ok(b) => axum::body::Bytes::from(b),
                Err(e) => return (url, Ok(Err(format!("could not encode the request: {e}")))),
            };
            let sent = peers
                .forward(
                    &url,
                    &path,
                    None,
                    bytes,
                    "application/json",
                    auth.as_deref(),
                )
                .await;
            let answer = match sent {
                Err(e) => Ok(Err(e)),
                Ok((status, bytes)) if status.is_success() => Ok(Ok(bytes)),
                // The request is wrong, not the node. Every other copy would
                // say the same, and "no copy answered" would hide what.
                Ok((status, bytes)) if status == axum::http::StatusCode::BAD_REQUEST => {
                    Err(ApiError::from_peer(status, &bytes))
                }
                Ok((status, bytes)) => Ok(Err(format!(
                    "answered {status}: {}",
                    String::from_utf8_lossy(&bytes)
                ))),
            };
            (url, answer)
        }
    });

    let mut got = Vec::new();
    let mut failed = Vec::new();
    for (url, answer) in futures::future::join_all(sends).await {
        match answer? {
            Ok(bytes) => got.push((url, bytes)),
            Err(e) => failed.push((url, e)),
        }
    }
    Ok((got, failed))
}

/// Ask every shard's holder, moving a shard on to its next copy when the
/// node holding the one tried could not be reached.
///
/// `run_local` is called with the shards this node answers for in a round,
/// which may be none and may be more than once: a shard whose remote copy
/// failed can fail over to a copy on this node. Every shard is answered
/// exactly once in total, so nothing is counted twice however many nodes
/// had to be tried.
async fn gather<L, F, T>(
    state: &AppState,
    readers: &[Vec<Option<String>>],
    path: &str,
    body: &serde_json::Value,
    authorization: Option<&str>,
    allow_partial: bool,
    mut run_local: L,
) -> ApiResult<(Vec<T>, Vec<axum::body::Bytes>, Vec<usize>)>
where
    L: FnMut(Vec<usize>) -> F,
    F: std::future::Future<Output = ApiResult<T>>,
{
    let mut attempt = vec![0usize; readers.len()];
    let mut done = vec![false; readers.len()];
    let mut mine: Vec<T> = Vec::new();
    let mut from_peers: Vec<axum::body::Bytes> = Vec::new();

    // Bounded by the deepest list of copies: every round either finishes or
    // moves at least one shard on to a copy it has not tried.
    let rounds = readers.iter().map(Vec::len).max().unwrap_or(1).max(1);

    for _ in 0..=rounds {
        if done.iter().all(|d| *d) {
            return Ok((mine, from_peers, Vec::new()));
        }
        let plan = match plan_shards(readers, &attempt, &done) {
            Ok(plan) => plan,
            Err(lost) => {
                if !allow_partial {
                    return Err(no_copy_left(&lost));
                }
                return Ok((mine, from_peers, lost));
            }
        };

        // This node is either reachable or the request would not be here, so
        // what it answers for is answered.
        if !plan.local.is_empty() {
            mine.push(run_local(plan.local.clone()).await?);
            for shard in &plan.local {
                done[*shard] = true;
            }
        }

        let (got, failed) = ask_peers(state, &plan, path, body, authorization).await?;
        for (url, bytes) in got {
            from_peers.push(bytes);
            for shard in plan.remote.get(&url).into_iter().flatten() {
                done[*shard] = true;
            }
        }
        for (url, why) in &failed {
            tracing::warn!(
                peer = %url,
                error = %why,
                "a node did not answer; trying the next copy of its shards"
            );
            for shard in plan.remote.get(url).into_iter().flatten() {
                attempt[*shard] += 1;
            }
        }
    }

    // Every shard was either answered or found to have no copies left, and
    // both are returned above. Reaching here would mean the round bound was
    // computed from a different list than the one being walked.
    Err(ApiError::from(WagonError::Internal(
        "this search kept failing over between copies without settling, which the \
         number of copies should have made impossible"
            .to_string(),
    )))
}

/// Run one search across every node holding a shard of the index.
///
/// Two round trips by default. The first asks each node for the document
/// frequencies of the query's terms; those are summed and handed back in the
/// second, so every node scores against the whole cluster's numbers and the
/// hits can be merged by score. `search_type=query_then_fetch` skips the
/// first trip and accepts Elasticsearch's answer instead -- see
/// [`wagon_core::stats`] for what that answer gets wrong.
async fn scatter(
    state: &AppState,
    req: &SearchRequest,
    authorization: Option<&str>,
    opts: Scatter,
) -> ApiResult<SearchResponse> {
    let started = Instant::now();
    let readers = state.engine.shard_readers(&req.index)?;
    let (_, budget) = search_deadline(state, req.timeout_ms);
    let deadline = Instant::now() + budget;

    // Phase one: the statistics, if the caller wants comparable scores.
    let (stats, mut missing) = if opts.global_idf {
        let body = serde_json::json!({ "req": req });
        let path = format!("/_internal/{}/_term_stats", req.index);
        let engine = state.engine.clone();
        let (mine, theirs, lost) = gather(
            state,
            &readers,
            &path,
            &body,
            authorization,
            opts.allow_partial,
            |shards| {
                let engine = engine.clone();
                let req = req.clone();
                async move {
                    if shards.is_empty() {
                        return Ok(wagon_core::stats::ClusterStats::default());
                    }
                    let index = req.index.clone();
                    blocking(move || engine.local_term_stats(&index, &req, Some(&shards))).await
                }
            },
        )
        .await?;

        let mut total = wagon_core::stats::ClusterStats::default();
        for part in &mine {
            total.merge(part);
        }
        for bytes in &theirs {
            total.merge(&decode::<wagon_core::stats::ClusterStats>("a peer", bytes)?);
        }
        (Some(total), lost)
    } else {
        (None, Vec::new())
    };

    // Phase two: the hits, scored against those statistics.
    //
    // Planned again from scratch rather than reusing phase one's assignment.
    // A node that answered the first call can still be gone by the second,
    // and a shard whose first copy has just failed should be asked of its
    // next one rather than counted as lost.
    let body = serde_json::json!({ "req": req, "stats": stats });
    let path = format!("/_internal/{}/_shard_search", req.index);
    let engine = state.engine.clone();
    let stats_for_local = stats.clone();
    let (mine, theirs, lost) = gather(
        state,
        &readers,
        &path,
        &body,
        authorization,
        opts.allow_partial,
        |shards| {
            let engine = engine.clone();
            let req = req.clone();
            let stats = stats_for_local.clone();
            async move {
                if shards.is_empty() {
                    return Ok(LocalSearch::default());
                }
                blocking(move || {
                    engine.search_local(&req, stats.as_ref(), Some(&shards), Some(deadline))
                })
                .await
            }
        },
    )
    .await?;
    for shard in lost {
        if !missing.contains(&shard) {
            missing.push(shard);
        }
    }

    let mut parts = mine;
    for bytes in &theirs {
        parts.push(decode("a peer", bytes)?);
    }
    let mut response = SearchResponse::default();
    let mut fruits = Vec::with_capacity(parts.len());
    for part in parts {
        response.total += part.response.total;
        response.timed_out |= part.response.timed_out;
        response.hits.extend(part.response.hits);
        match part.agg_fruits {
            Some(f) => fruits.push(f),
            None if req.aggs.is_empty() => {}
            // A node from before aggregations crossed the wire. Leaving its
            // documents out of the counts would be an answer that is wrong
            // and looks right.
            None => {
                return Err(ApiError::from(WagonError::Internal(
                    "a node holding shards of this index returned no aggregations for \
                     them; every node has to run a version that can send them"
                        .to_string(),
                )))
            }
        }
    }
    if !req.aggs.is_empty() {
        response.aggs = state.engine.merge_aggs(req, fruits)?;
    }

    if !missing.is_empty() {
        missing.sort_unstable();
        tracing::warn!(
            shards = ?missing,
            "answering a search without these shards because allow_partial_search_results was set"
        );
        // The caller asked for this. The one thing worse than a partial
        // answer is a partial answer that looks complete.
        response.timed_out = true;
    }

    // Comparable because every node used the same statistics -- or, with
    // `query_then_fetch`, not comparable, which is what that asked for. The
    // id breaks ties so two runs over the same data agree; float equality
    // across nodes would not.
    let order = crate::engine::merge_order(req);
    response
        .hits
        .sort_by(|a, b| crate::mem::search::compare_hits(a, b, order));
    response.hits = response
        .hits
        .into_iter()
        .skip(req.from)
        .take(req.size)
        .collect();
    response.took_ms = started.elapsed().as_millis() as u64;
    Ok(response)
}

fn decode<T: serde::de::DeserializeOwned>(who: &str, bytes: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        ApiError::from(WagonError::Internal(format!(
            "{who} answered with something this node could not read: {e}"
        )))
    })
}

/// Refusing is the default, and the error says how to choose otherwise.
///
/// Elasticsearch would have returned 200 here with the reachable shards'
/// hits and a count of failed shards somewhere in the response body, which
/// almost nothing reads. A search missing a shard's documents is not a
/// slower search, it is a different answer, and the caller cannot tell.
fn no_copy_left(shards: &[usize]) -> ApiError {
    ApiError::from(WagonError::Internal(format!(
        "shard(s) {shards:?} of this index could not be read: every node holding a \
         copy was tried and none answered. The result would have been missing those \
         documents without saying so. Pass `allow_partial_search_results=true` to \
         accept an incomplete answer, which is then marked `timed_out`."
    )))
}
