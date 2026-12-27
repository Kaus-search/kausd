//! Sending a request about one document to the node that holds it.
//!
//! A bulk is sorted by node and a search is scattered, but a request naming a
//! single document has exactly one node that can answer it, so it is sent
//! there as it arrived and the answer comes back unchanged. Without this a
//! client talking to any node but the right one was told which node to ask,
//! which is a thing clients do not know how to do.
//!
//! One hop, as everywhere else: a request that was already forwarded is
//! answered here or refused here.

use super::AppState;
use crate::error::ApiResult;
use crate::forward::Peers;
use axum::body::Bytes;
use axum::http::{header, HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use wagon_core::{WagonError, WriteOp};

/// The request to repeat at the other node.
pub(crate) struct Request<'a> {
    pub method: Method,
    /// Already escaped: see [`path`].
    pub path: String,
    pub query: Option<&'a str>,
    pub body: Bytes,
}

/// An escaped path from its segments. An id is whatever the caller's key was,
/// slashes and spaces included.
pub(crate) fn path(segments: &[&str]) -> String {
    let mut url = reqwest::Url::parse("http://node/").expect("a constant");
    url.path_segments_mut()
        .expect("an http URL has a path")
        .clear()
        .extend(segments);
    url.path().to_string()
}

/// Send a write to the node that leads the shard it belongs to.
///
/// `None` when that is this node. A node holding only a replica of the shard
/// is not it: a write applied there would be one the primary never saw, and
/// would be overwritten by the next one it did.
pub(crate) async fn write(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    op: &WriteOp,
    request: Request<'_>,
) -> ApiResult<Option<Response>> {
    if !state.engine.is_distributed(index) || Peers::already_forwarded(headers).is_some() {
        return Ok(None);
    }
    match state.engine.route_op_to_peer(index, op)? {
        Some(url) => send(state, headers, &url, request).await.map(Some),
        None => Ok(None),
    }
}

/// Send a read of one document to a node holding a copy of it.
///
/// `None` when this node has one, and also when the index routes on a field:
/// the id then says nothing about where the document is, and the engine's own
/// refusal explains that better than a guess at a node would.
pub(crate) async fn read(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    id: &str,
    request: Request<'_>,
) -> ApiResult<Option<Response>> {
    match holder(state, headers, index, id)? {
        Some(url) => send(state, headers, &url, request).await.map(Some),
        None => Ok(None),
    }
}

/// The node to ask for one document, or `None` to look here.
pub(crate) fn holder(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    id: &str,
) -> ApiResult<Option<String>> {
    if !state.engine.is_distributed(index)
        || Peers::already_forwarded(headers).is_some()
        || state.engine.schema_of(index)?.routing_field.is_some()
    {
        return Ok(None);
    }
    Ok(state.engine.route_to_peer(index, Some(id))?)
}

async fn send(
    state: &AppState,
    headers: &HeaderMap,
    url: &str,
    request: Request<'_>,
) -> ApiResult<Response> {
    let (status, bytes) = state
        .peers
        .send(
            request.method,
            url,
            &request.path,
            request.query,
            request.body,
            "application/json",
            Peers::authorization(headers).as_deref(),
        )
        .await
        .map_err(WagonError::Internal)?;
    Ok((status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

/// Refresh the other nodes holding shards of an index, and name the ones that
/// did not.
///
/// A refresh asks for everything written so far to be searchable, and a
/// search asks every node. One that reached only the node it was sent to left
/// the documents on the others missing from the very next search.
///
/// Named rather than failed on: a replicated index goes on without a node, and
/// a refresh that errored whenever one was down would not.
pub(crate) async fn refresh_peers(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
) -> ApiResult<Vec<String>> {
    if !state.engine.is_distributed(index) || Peers::already_forwarded(headers).is_some() {
        return Ok(Vec::new());
    }
    let schema = state.engine.schema_of(index)?;
    let named = schema.nodes();
    let mut peers = state.engine.peer_nodes();
    peers.retain(|(node, _)| named.contains(&node.as_str()));
    let sends = peers.into_iter().map(|(node, url)| async move {
        let request = Request {
            method: Method::POST,
            path: path(&["v1", "indices", index, "_refresh"]),
            query: None,
            body: Bytes::new(),
        };
        match send(state, headers, &url, request).await {
            Ok(answer) if answer.status().is_success() => None,
            _ => Some(node),
        }
    });
    let failed = futures::future::join_all(sends).await;
    Ok(failed.into_iter().flatten().collect())
}
