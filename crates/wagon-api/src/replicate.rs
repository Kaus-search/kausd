//! Getting a shard's writes onto the nodes holding its other copies.
//!
//! A replica is only worth having if it has the data, and the moment at
//! which it gets it decides what the cluster promises. Wagon ships a write to
//! every copy *before* answering the client, so a write that has been
//! acknowledged is on every copy that was reachable, and losing the primary
//! immediately afterwards does not lose the write. Elasticsearch makes the
//! same promise and pays the same latency for it; what it does differently
//! is read from replicas by preference, which is why a read there can
//! precede a write it followed.
//!
//! The protocol is deliberately not "send the write". It is "send the log
//! from where you are", and the replica answers with where it is now. That
//! single shape covers three cases that would otherwise be three mechanisms:
//!
//!   * the steady state, where the replica is one event behind;
//!   * a replica that missed a push while unreachable, which asks for the
//!     offset it is actually at and is sent everything since;
//!   * a replica that has just started, whose checkpoint says where it got
//!     to before it stopped.
//!
//! The sender never has to be right about where a replica is. It guesses,
//! the replica corrects it, and the correction is the same message as the
//! acknowledgement. Nothing is persisted about a peer, so nothing about a
//! peer can be stale.
//!
//! What this does not do is decide *when* a replica should take over.
//! Reads fail over on their own -- any copy can answer one -- but a
//! replica that started accepting writes while the primary was merely
//! unreachable would be a second primary, and the two would diverge.
//! Choosing between them safely needs agreement among a majority, and
//! nothing in this file has it.
//!
//! Taking over is therefore asked for from outside, through
//! `POST /v1/_cluster/promote` (see [`crate::routes`]), which rotates the
//! new leader to the front of the shard's copy list and refuses while the
//! old one still answers. Under Kubernetes the operator makes that call
//! automatically, which is safe because it is leader-elected through a
//! Lease and so is borrowing etcd's agreement rather than inventing one.

use crate::error::{ApiError, ApiResult};
use crate::routes::AppState;
use serde::{Deserialize, Serialize};
use wagon_core::{LogOffset, WagonError, WriteEvent};

/// How many events one push carries. A catch-up after an outage walks the
/// log in chunks of this rather than trying to send it all at once.
const BATCH: usize = 512;

/// How many chunks one write may spend catching a replica up before giving
/// up and leaving the rest to the next write.
///
/// A replica that is far behind must not make an unrelated client's write
/// wait for the whole backlog. It stays behind, reads keep going to the
/// primary, and the next write moves it along again.
const MAX_CHUNKS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Push {
    /// The node these events came from, which is the one whose shards the
    /// receiver holds replicas of.
    pub from_node: String,
    /// The sender's name for the log they came out of.
    pub stream: String,
    /// May be empty: an empty push is how a sender asks where a replica is
    /// without assuming anything.
    pub events: Vec<WriteEvent>,
    /// Whether the client asked for the write to be visible immediately.
    ///
    /// Carried through rather than left to the replica's own commit
    /// cadence, because `refresh=true` means "I will look for this next",
    /// and a copy that has the document but has not committed it answers
    /// exactly as though it never got it. The cost is a commit per
    /// refreshed write on every copy, which is what the caller asked for by
    /// asking for a refresh.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pushed {
    /// The offset the replica wants next. Authoritative.
    pub next: LogOffset,
}

/// Ship everything the replicas of this index's shards have not got.
///
/// Returns how many copies are now current, counting this node. A peer that
/// could not be reached is logged and skipped: the write is already durable
/// here, and failing it would throw away work the client has been told
/// nothing about yet. The count is what the caller reports, so a client that
/// cares can see it did not reach everyone.
pub async fn after_write(
    state: &AppState,
    index: &str,
    authorization: Option<&str>,
    refresh: bool,
) -> usize {
    let peers = match state.engine.replication_peers(index) {
        Ok(peers) if peers.is_empty() => return 1,
        Ok(peers) => peers,
        Err(e) => {
            // The index is gone, or was never there. The write path has
            // already said so to the client; there is nothing to replicate.
            tracing::debug!(index, error = %e, "no replication for this index");
            return 1;
        }
    };
    let streams = match state.engine.log_streams(index) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(index, error = %e, "could not read this index's write streams");
            return 1;
        }
    };

    let sends = peers.iter().map(|url| {
        let streams = streams.clone();
        async move {
            for stream in &streams {
                if let Err(e) = catch_up(state, index, url, stream, authorization, refresh).await {
                    tracing::warn!(
                        index,
                        peer = %url,
                        stream = %stream,
                        error = %e,
                        "a replica did not take this write; it stays behind until the next one"
                    );
                    return false;
                }
            }
            true
        }
    });
    let current = futures::future::join_all(sends)
        .await
        .into_iter()
        .filter(|ok| *ok)
        .count();
    current + 1
}

/// Send one peer everything it is missing on one stream.
async fn catch_up(
    state: &AppState,
    index: &str,
    url: &str,
    stream: &str,
    authorization: Option<&str>,
    refresh: bool,
) -> Result<(), String> {
    // Ask rather than assume. An empty push costs one round trip and makes
    // every other case the same case.
    let mut next = tell(state, index, url, stream, Vec::new(), authorization, false).await?;

    for _ in 0..MAX_CHUNKS {
        let events = state
            .engine
            .log_batch(index, stream, next, BATCH)
            .map_err(|e| format!("reading this node's log from {next}: {e}"))?;
        if events.is_empty() {
            return Ok(());
        }
        let sent = events.len();
        let answered = tell(state, index, url, stream, events, authorization, refresh).await?;
        if answered <= next {
            // The replica did not move. Sending the same events again would
            // spin, and the reason it did not move is its own to report.
            return Err(format!(
                "sent {sent} event(s) from offset {next} and the replica still wants \
                 {answered}: it is not applying what it is given"
            ));
        }
        next = answered;
    }
    Err(format!(
        "this replica is more than {} events behind and is still catching up; it \
         will keep catching up as writes continue",
        BATCH * MAX_CHUNKS
    ))
}

async fn tell(
    state: &AppState,
    index: &str,
    url: &str,
    stream: &str,
    events: Vec<WriteEvent>,
    authorization: Option<&str>,
    refresh: bool,
) -> Result<LogOffset, String> {
    let body = serde_json::to_vec(&Push {
        from_node: state.peers.node_id().to_string(),
        stream: stream.to_string(),
        events,
        refresh,
    })
    .map_err(|e| format!("encoding a replication push: {e}"))?;
    let path = format!("/_internal/{index}/_replicate");
    let (status, bytes) = state
        .peers
        .forward(
            url,
            &path,
            None,
            body.into(),
            "application/json",
            authorization,
        )
        .await?;
    if !status.is_success() {
        return Err(format!(
            "answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        ));
    }
    let pushed: Pushed = serde_json::from_slice(&bytes)
        .map_err(|e| format!("a replica answered with something unreadable: {e}"))?;
    Ok(pushed.next)
}

/// `POST /_internal/{index}/_replicate`: take a primary's events.
pub async fn receive(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(index): axum::extract::Path<String>,
    axum::Json(push): axum::Json<Push>,
) -> ApiResult<axum::Json<Pushed>> {
    if push.from_node == state.peers.node_id() {
        // A node replicating to itself means the placement names it as both
        // the primary and a replica of one shard, which the schema check
        // refuses -- so this is a loop, and answering it would hide one.
        return Err(ApiError::from(WagonError::BadRequest(format!(
            "node `{}` was sent a replication push naming itself as the source",
            state.peers.node_id()
        ))));
    }
    let engine = state.engine.clone();
    let next = crate::routes::blocking(move || {
        engine.apply_replicated(
            &index,
            &push.from_node,
            &push.stream,
            &push.events,
            push.refresh,
        )
    })
    .await?;
    Ok(axum::Json(Pushed { next }))
}

/// Wait for a write to reach the other copies before answering the client.
///
/// A layer rather than a call in each write handler, because there are a
/// dozen write handlers across two API surfaces and the one that got missed
/// would be the one that lost data. The route table in `wagon-auth` already
/// says which requests write; this reuses that answer rather than keeping a
/// second list that could disagree with it.
///
/// Only successful writes are shipped. A refused write changed nothing, and
/// a failed one has already told the client so.
pub async fn layer(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    let refresh = request
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|p| p == "refresh=true" || p == "refresh"));
    let authorization = crate::forward::Peers::authorization(request.headers());
    // A push from one node to another is already replication, and shipping
    // it on would be a replica replicating its replica. Every other
    // node-to-node request is exempt for the same reason -- it is a part of
    // a request whose own node will replicate it.
    //
    // Deliberately *not* exempt: an ordinary write forwarded here because
    // this node leads the shard. That request arrives with a
    // forwarded-by header and it is exactly the one that must be
    // replicated, since this node is the only one that will apply it.
    let internal = path.starts_with("/_internal/");

    let response = next.run(request).await;
    if internal || !response.status().is_success() {
        return response;
    }

    match wrote_to(&method, &path) {
        Wrote::Nothing => response,
        Wrote::Index(index) => {
            after_write(&state, &index, authorization.as_deref(), refresh).await;
            response
        }
        Wrote::Several => {
            // A bulk request that names its index per line. Which indices it
            // touched is in a body this layer has already handed on, so
            // every replicated index is brought up to date -- each is one
            // round trip that finds nothing when nothing changed.
            let Ok(names) = state.engine.list_indices() else {
                return response;
            };
            for name in names {
                after_write(&state, &name, authorization.as_deref(), refresh).await;
            }
            response
        }
    }
}

enum Wrote {
    Nothing,
    Index(String),
    Several,
}

fn wrote_to(method: &str, path: &str) -> Wrote {
    use wagon_auth::policy::Action;
    use wagon_auth::request::{required, Required};
    match required(method, path) {
        Some(Required::Action(Action::Write(index))) => Wrote::Index(index),
        Some(Required::Action(Action::WriteAny)) => Wrote::Several,
        _ => Wrote::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_routes_are_the_ones_that_replicate() {
        assert!(matches!(
            wrote_to("POST", "/v1/indices/posts/_bulk"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("DELETE", "/v1/indices/posts/_doc/1"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("POST", "/v1/indices/posts/_update"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("POST", "/posts/_doc"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(wrote_to("POST", "/_bulk"), Wrote::Several));
    }

    #[test]
    fn a_read_does_not_replicate() {
        // Shipping the log after a search would turn every query into a
        // round trip to every replica.
        for (method, path) in [
            ("POST", "/v1/indices/posts/_search"),
            ("GET", "/v1/indices"),
            ("GET", "/healthz"),
            ("GET", "/metrics"),
            ("POST", "/posts/_search"),
        ] {
            assert!(
                matches!(wrote_to(method, path), Wrote::Nothing),
                "{method} {path} should not trigger replication"
            );
        }
    }
}
