//! What one node asks another during a search that spans nodes.
//!
//! These are not part of the public surface and nothing outside the cluster
//! should call them, but they are authenticated and authorized exactly like
//! every other route: the index is in the path so that the usual check
//! applies, and a caller who may not read an index cannot read it here
//! either. A coordinator sends the caller's own credentials on, so reaching
//! an index through a peer grants no more than reaching it directly.

use super::{blocking, search_deadline, AppState};
use crate::engine::LocalSearch;
use crate::error::{ApiError, ApiResult};
use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;
use wagon_core::search::SearchRequest;
use wagon_core::stats::ClusterStats;
use wagon_core::suggest::{Candidates, TermSuggest};

/// The body of a shard search: the request, and the statistics to score it
/// against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardSearch {
    pub req: SearchRequest,
    /// Absent means score against this node's own numbers, which is what
    /// `search_type=query_then_fetch` asks for.
    #[serde(default)]
    pub stats: Option<ClusterStats>,
    /// Which shards to answer for. The coordinator decides, because with
    /// replication two nodes hold copies of the same shard and each
    /// answering for everything it holds would count those documents twice.
    /// Absent means every shard this node holds, which is what an
    /// unreplicated index amounts to.
    #[serde(default)]
    pub shards: Option<Vec<usize>>,
}

/// The body of a term-statistics request: the query, and the shards to
/// count. Same reason as above -- a document counted twice is a document
/// that looks twice as common as it is, and every score moves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermStatsRequest {
    pub req: SearchRequest,
    #[serde(default)]
    pub shards: Option<Vec<usize>>,
}

/// The index in the path is what the authorization check read. If the body
/// names a different one, the check was about the wrong index -- which is
/// the whole of the bypass -- so the request is refused rather than
/// reconciled.
fn same_index(path: &str, body: &str) -> ApiResult<()> {
    if path != body {
        return Err(ApiError::bad_request(format!(
            "this request is addressed to index {path:?} and its body searches \
             {body:?}. They must be the same index."
        )));
    }
    Ok(())
}

/// `POST /_internal/{index}/_term_stats`: what this node's shards know about
/// the terms in this query.
pub async fn term_stats(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Json(body): Json<TermStatsRequest>,
) -> ApiResult<Json<ClusterStats>> {
    same_index(&index, &body.req.index)?;
    state.limits.check(&body.req)?;
    let engine = state.engine.clone();
    let stats = blocking(move || {
        let idx = body.req.index.clone();
        engine.local_term_stats(&idx, &body.req, body.shards.as_deref())
    })
    .await?;
    Ok(Json(stats))
}

/// The body of a request for the terms near some words.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestLocal {
    pub specs: BTreeMap<String, TermSuggest>,
    /// As in [`ShardSearch`].
    #[serde(default)]
    pub shards: Option<Vec<usize>>,
}

/// `POST /_internal/{index}/_suggest`: what this node's shards hold near each
/// word, for the coordinator to add up and choose from.
pub async fn suggest(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Json(body): Json<SuggestLocal>,
) -> ApiResult<Json<BTreeMap<String, Vec<Candidates>>>> {
    state.limits.check_suggest(&body.specs)?;
    let engine = state.engine.clone();
    let found =
        blocking(move || engine.suggest_local(&index, &body.specs, body.shards.as_deref())).await?;
    Ok(Json(found))
}

/// `POST /_internal/{index}/_shard_search`: the best `from + size` hits from
/// this node's shards, scored against the statistics the coordinator sent.
///
/// `from` is deliberately not applied here. The coordinator pages once over
/// every node's hits; paging here would skip a different `from` per node.
pub async fn shard_search(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Json(body): Json<ShardSearch>,
) -> ApiResult<Json<LocalSearch>> {
    same_index(&index, &body.req.index.clone())?;
    state.limits.check(&body.req)?;
    let (_, budget) = search_deadline(&state, body.req.timeout_ms);
    let deadline = Instant::now() + budget;
    let engine = state.engine.clone();
    let response = blocking(move || {
        engine.search_local(
            &body.req,
            body.stats.as_ref(),
            body.shards.as_deref(),
            Some(deadline),
        )
    })
    .await?;
    Ok(Json(response))
}
