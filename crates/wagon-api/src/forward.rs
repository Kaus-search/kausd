//! Sending a request to the node that can answer it.
//!
//! A distributed index places each shard on a node. A request that routes to
//! a shard this node does not hold cannot be answered here, and the useful
//! thing to do with it is not to refuse but to ask the node that holds it.
//!
//! This lives at the HTTP layer rather than in the engine, and deliberately.
//! The engine is synchronous and knows about indexes and shards; it has no
//! business holding a connection pool. What it does know is *where* a shard
//! is, and that is all it has to say -- `Engine::route_to_peer` returns a
//! node's base URL and this module does the rest.
//!
//! A forwarded request carries the caller's own `Authorization` header. The
//! peer then authenticates and authorizes exactly the identity that made the
//! request, against its own copy of the credentials file, so going through a
//! coordinator can never grant more than going to the node directly. The
//! alternative -- a shared node credential -- would mean every node trusting
//! every other node's idea of who was asking, and one compromised node
//! reading every index.
//!
//! One hop, never two. A forwarded request carries a header saying so, and a
//! node that receives one will not forward it again: if the placement two
//! nodes are reading has somehow diverged, the request fails with an error
//! that says which nodes disagreed, rather than going round between them
//! until something times out.

use axum::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use std::time::Duration;

/// Marks a request that has already been forwarded once.
pub const FORWARDED_BY: &str = "x-wagon-forwarded-by";

/// The same header as nodes up to 1.7 know it. Sent and read alongside the new
/// one, so that a cluster upgraded one node at a time never has a node that
/// takes a forwarded request for a fresh one and forwards it again.
const FORWARDED_BY_OLD: &str = "x-kaus-forwarded-by";

/// A client for talking to the other nodes.
#[derive(Clone)]
pub struct Peers {
    http: reqwest::Client,
    /// This node's name, for the loop-guard header and its error.
    node_id: String,
    /// In place of the client's, for a request that takes as long as it takes.
    timeout: Option<Duration>,
}

impl Peers {
    #[must_use]
    pub fn new(node_id: String, request_timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(request_timeout)
            // Far more than two machines that can reach each other need. One
            // that is switched off never answers, and a write waits for this.
            .connect_timeout(Duration::from_secs(2))
            // A node talks to a handful of peers over and over, so the pool
            // matters more than it would for scattered traffic: without kept
            // connections every forwarded request pays a TCP handshake, which
            // on a query that takes under a millisecond is most of its cost.
            .pool_max_idle_per_host(32)
            // Nagle's algorithm holds a small write back, waiting to see
            // whether more follows so it can send one segment instead of
            // two. Paired with the receiver's delayed acknowledgement that
            // is a standoff which resolves on a timer, and the timer is
            // tens of milliseconds against a search answered in about
            // three. A forwarded request is small and complete, so there
            // is never more to come and the wait buys nothing.
            //
            // Not measured here, and it cannot be: over loopback the
            // kernel acknowledges immediately, so the stall this prevents
            // does not occur on one machine and a benchmark run on one
            // shows no difference either way. It shows up between real
            // machines, which is the only place a request is forwarded.
            .tcp_nodelay(true)
            .build()
            .expect("an HTTP client with no TLS roots to load cannot fail to build");
        Peers {
            http,
            node_id,
            timeout: None,
        }
    }

    /// The same peers, given this long to answer.
    #[must_use]
    pub fn within(&self, timeout: Duration) -> Self {
        Peers {
            timeout: Some(timeout),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// The caller's `Authorization` header, to send on with a forwarded
    /// request so the peer sees the same identity this node did.
    #[must_use]
    pub fn authorization(headers: &HeaderMap) -> Option<String> {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
    }

    /// Whether this request has already been forwarded by another node.
    #[must_use]
    pub fn already_forwarded(headers: &HeaderMap) -> Option<String> {
        headers
            .get(FORWARDED_BY)
            .or_else(|| headers.get(FORWARDED_BY_OLD))
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
    }

    /// Send a request on to the node that holds the shard, and return its
    /// answer unchanged.
    ///
    /// The peer's status and body are passed through as they are, including
    /// its errors: the caller asked this cluster a question, and the answer
    /// is the answer whichever node produced it. Only a failure to reach the
    /// peer at all becomes an error of this node's own, because that is the
    /// one thing the peer cannot tell anybody about.
    pub async fn forward(
        &self,
        base_url: &str,
        path: &str,
        query: Option<&str>,
        body: Bytes,
        content_type: &str,
        authorization: Option<&str>,
    ) -> Result<(StatusCode, Bytes), String> {
        self.send(
            axum::http::Method::POST,
            base_url,
            path,
            query,
            body,
            content_type,
            authorization,
        )
        .await
    }

    /// Whether a peer answers its liveness probe.
    ///
    /// `/healthz` rather than anything that touches an index: the question
    /// is whether the node is there, and a node too loaded to answer a
    /// search is still a node whose shards are not lost.
    pub async fn reachable(&self, base_url: &str) -> bool {
        self.http
            .get(format!("{base_url}/healthz"))
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }

    /// The same, as a PUT. A handful of endpoints are PUTs, and a peer's
    /// router matches on the method as much as on the path.
    pub async fn put(
        &self,
        base_url: &str,
        path: &str,
        body: Bytes,
        content_type: &str,
        authorization: Option<&str>,
    ) -> Result<(StatusCode, Bytes), String> {
        self.send(
            axum::http::Method::PUT,
            base_url,
            path,
            None,
            body,
            content_type,
            authorization,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send(
        &self,
        method: axum::http::Method,
        base_url: &str,
        path: &str,
        query: Option<&str>,
        body: Bytes,
        content_type: &str,
        authorization: Option<&str>,
    ) -> Result<(StatusCode, Bytes), String> {
        let url = match query {
            Some(q) if !q.is_empty() => format!("{base_url}{path}?{q}"),
            _ => format!("{base_url}{path}"),
        };
        let mut sending = self
            .http
            .request(method, &url)
            .header("content-type", content_type)
            .header(FORWARDED_BY, &self.node_id)
            .header(FORWARDED_BY_OLD, &self.node_id)
            .body(body);
        if let Some(auth) = authorization {
            sending = sending.header(axum::http::header::AUTHORIZATION, auth);
        }
        if let Some(timeout) = self.timeout {
            sending = sending.timeout(timeout);
        }
        let sent = sending
            .send()
            .await
            .map_err(|e| format!("could not reach the node holding this shard at {url}: {e}"))?;
        let status = sent.status();
        let bytes = sent
            .bytes()
            .await
            .map_err(|e| format!("the node at {url} answered but the body did not arrive: {e}"))?;
        Ok((status, bytes))
    }
}
