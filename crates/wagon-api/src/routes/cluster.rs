//! Changing who leads a shard.
//!
//! `POST /v1/_cluster/promote` asks this node to take over shards whose
//! leader is gone. It is the manual half of failover: Wagon does not promote
//! on its own, because a node that cannot reach another knows only that it
//! cannot reach it, and two nodes that both decide they lead will both
//! accept writes and diverge. Something that can see the whole cluster has
//! to decide -- a person, or the Kubernetes operator, which is safe to
//! decide because it is leader-elected through the API server and so is
//! borrowing etcd's agreement rather than inventing its own.
//!
//! What this route adds on top of the engine's mechanics is the one check
//! the engine cannot make: it asks the current leader whether it is alive,
//! and refuses unless it is not, or the caller insists.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::error::{ApiError, ApiResult};

#[derive(Debug, Deserialize)]
pub struct PromoteRequest {
    pub index: String,
    /// One shard, or every shard of the index this node could take over.
    #[serde(default)]
    pub shard: Option<usize>,
    /// Promote even though the current leader answers. Split-brain in one
    /// word, and it exists only because a leader can be reachable and still
    /// be the wrong one -- a node being drained, a network that is healthy
    /// in one direction. The caller is asserting it knows that; this route
    /// cannot.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PromoteResponse {
    pub promoted: Vec<crate::engine::Promoted>,
    pub skipped: Vec<crate::engine::Skipped>,
}

/// `POST /v1/_cluster/promote`.
pub async fn promote(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<PromoteRequest>,
) -> ApiResult<(StatusCode, Json<PromoteResponse>)> {
    let census = state
        .engine
        .census()?
        .into_iter()
        .find(|c| c.index == req.index)
        .ok_or_else(|| ApiError::from(wagon_core::WagonError::IndexNotFound(req.index.clone())))?;
    if census.shards.is_empty() {
        return Err(ApiError::bad_request(format!(
            "index `{}` does not place its shards across nodes, so there is no \
             leadership to take over.",
            req.index
        )));
    }

    // Which shards this call is really about, and who leads each of them
    // now. Asked before anything is promoted, because the refusal below
    // depends on it.
    let wanted: Vec<usize> = match req.shard {
        Some(s) => vec![s],
        None => (0..census.shards.len()).collect(),
    };
    let peers: std::collections::BTreeMap<String, String> =
        state.engine.peer_nodes().into_iter().collect();

    let mut alive = Vec::new();
    if !req.force {
        // One probe per distinct leader, not per shard: a node leading four
        // shards is one question, and asking it four times would turn a
        // slow node into four timeouts.
        let mut leaders: Vec<&str> = wanted
            .iter()
            .filter_map(|s| census.shards.get(*s))
            .filter_map(|copies| copies.first())
            .map(String::as_str)
            .collect();
        leaders.sort_unstable();
        leaders.dedup();
        for leader in leaders {
            let Some(url) = peers.get(leader) else {
                // Not a peer of ours: either this node itself, or a node
                // this one was never told about. Neither is something we
                // can probe, and the engine will skip it with a reason.
                continue;
            };
            if state.peers.reachable(url).await {
                alive.push(leader.to_string());
            }
        }
    }

    if !alive.is_empty() {
        return Err(ApiError::from(wagon_core::WagonError::AlreadyExists(
            format!(
                "node(s) {} still lead shards of index `{}` and answered a health \
                 check just now. Promoting beside a live leader gives the index two \
                 of them, both accepting writes, and the writes they take in the \
                 meantime cannot afterwards be merged. Stop the old leader first, or \
                 pass \"force\": true if you know it is gone and its health check is \
                 lying.",
                alive.join(", "),
                req.index
            ),
        )));
    }

    let auth = crate::forward::Peers::authorization(&headers);
    let (engine, index, shard) = (state.engine.clone(), req.index.clone(), req.shard);
    // Nor beside a move of one of them, which has made its own next placement
    // and would undo this one or be undone by it. A move that lost a node it
    // needs gives up by itself, and one whose driver is gone is over.
    let token = format!("promotion-{}", uuid::Uuid::new_v4());
    if let Err(held) = state
        .relocations
        .hold(&index, &token, state.peers.node_id())
    {
        if super::relocation::still_moving(&state, &index, &held, &auth).await == Some(true) {
            return Err(ApiError::from(wagon_core::WagonError::AlreadyExists(
                format!(
                    "a shard of index `{index}` is being moved (move `{}`, driven by node \
                     `{}`). Ask again when that is done, or has given up, which it does \
                     seconds after a node it needs is gone",
                    held.token, held.by
                ),
            )));
        }
        state.relocations.let_go(&held.token);
        let _ = state
            .relocations
            .hold(&index, &token, state.peers.node_id());
    }
    let outcome = super::blocking(move || engine.take_over_shards(&index, shard)).await;
    state.relocations.let_go(&token);
    let outcome = outcome?;

    // The placement changed, so every other node's copy of the schema is now
    // wrong -- including, when it comes back, the node that was demoted.
    // Unreachable peers are not an error here: this call runs precisely
    // because a node is unreachable, and refusing to fail over while a node
    // is down would be a failover that only works when it is not needed.
    let mut unreachable = Vec::new();
    if !outcome.promoted.is_empty() {
        if let Ok(schema) = state.engine.schema_of(&req.index) {
            let body = serde_json::to_vec(&schema).map_err(wagon_core::WagonError::from)?;
            let path = format!("/v1/indices/{}/_schema", req.index);
            for (node, url) in peers.iter() {
                match state
                    .peers
                    .put(
                        url,
                        &path,
                        body.clone().into(),
                        "application/json",
                        auth.as_deref(),
                    )
                    .await
                {
                    Ok((status, _)) if status.is_success() => {}
                    _ => unreachable.push(node.clone()),
                }
            }
        }
    }

    let mut skipped = outcome.skipped;
    for node in unreachable {
        skipped.push(crate::engine::Skipped {
            index: req.index.clone(),
            shard: usize::MAX,
            reason: format!(
                "node `{node}` could not be told about the new placement and will \
                 still believe the old leader leads. It is told when it can be reached \
                 again; until then, writes it forwards may be refused."
            ),
        });
    }

    let code = if outcome.promoted.is_empty() {
        // Nothing moved. Not an error -- asking twice must be safe, and the
        // second ask is this -- but not a 201 either.
        StatusCode::OK
    } else {
        StatusCode::OK
    };
    Ok((
        code,
        Json(PromoteResponse {
            promoted: outcome.promoted,
            skipped,
        }),
    ))
}

/// `PUT /v1/indices/{index}/_schema`, the one-hop half of a promotion.
///
/// Separate from index creation because it replaces a placement rather than
/// refusing one that exists, and separate from a general schema edit because
/// it is not one: everything but `shard_nodes` must match what is already
/// here, and a request that changes a field is refused rather than applied.
pub async fn put_schema(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    let incoming: wagon_core::schema::IndexSchema =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("schema: {e}")))?;
    if incoming.name != index {
        return Err(ApiError::bad_request(format!(
            "schema name `{}` does not match path `{index}`",
            incoming.name
        )));
    }
    let engine = state.engine.clone();
    super::blocking(move || engine.adopt_placement(&index, incoming)).await?;
    Ok(Json(serde_json::json!({"acknowledged": true})))
}
