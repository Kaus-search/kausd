//! Talking to the wagond pods the operator manages.
//!
//! Two jobs live here: applying `spec.indices` to each replica, and asking a
//! replica to take a snapshot. Both are HTTP/1 to a pod on the cluster
//! network, one connection per request. No pooling: the operator makes a
//! handful of requests every few minutes, and a pooled connection to a pod
//! that is being rolled is a connection that is about to break anyway.
//!
//! # http and https
//!
//! A [`Node`] carries the TLS client it should use, or `None` for plain
//! HTTP. `None` is the default and is the path a cluster without
//! `WAGON_TLS_CERT` takes — the same `TcpStream` straight into
//! `hyper::client::conn::http1::handshake` as before TLS existed here. With a
//! client attached, the only difference is a `tokio_rustls` handshake between
//! those two steps; everything after it is the same code. See
//! [`crate::tls`] for what gets trusted and why.
//!
//! # Why every replica, and not just the leader
//!
//! Creating an index in wagond is **not** an event on the write log — the
//! engine writes `schemas/{name}.json` next to the data and reads it back at
//! boot (see `create_index` in `crates/wagon-api/src/tantivy_engine/mod.rs`).
//! So an index created on replica 0 alone does not reach the followers over
//! the log; they learn about it only when they next restore a snapshot that
//! contains it, and until then they reject the replicated writes for it.
//! Applying the declared schema to every replica is therefore not belt and
//! braces, it is the only thing that works.
//!
//! The PUT is safe to repeat: wagond answers an identical schema with 200 and
//! does no work at all — the comparison is in memory and writes nothing. A
//! *different* schema is a 409, which is the whole subject of
//! [`Outcome::Refused`].

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tracing::debug;

use crate::crd::IndexSpec;
use crate::tls::Tls;

/// One request's whole budget: connect, write, read. Short on purpose. The
/// operator is doing this inside a reconcile pass, and a pod that cannot
/// answer in this long is a pod we should report on and come back to, not one
/// to sit and wait for.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A snapshot is the one call here that does real work — it writes all three
/// stores out — so it gets its own, longer budget.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("connecting to {addr}: {source}")]
    Connect {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("http to {addr}: {source}")]
    Http {
        addr: String,
        #[source]
        source: hyper::Error,
    },
    #[error("{addr} did not answer within {}s", .timeout.as_secs())]
    Timeout { addr: String, timeout: Duration },
    #[error("{addr} answered {status} to {path}: {body}")]
    Server {
        addr: String,
        path: String,
        status: u16,
        body: String,
    },
    #[error("{addr} answered something unreadable to {path}: {source}")]
    Body {
        addr: String,
        path: String,
        #[source]
        source: serde_json::Error,
    },
    /// The TLS handshake was refused. Kept apart from [`Error::Connect`] on
    /// purpose: the TCP connection succeeded, so this is never a network
    /// policy or a pod that has not started — it is the certificate, and
    /// rustls' own words come through verbatim ("invalid peer certificate:
    /// UnknownIssuer", "certificate not valid for name ...") because they are
    /// the diagnosis. A request that reaches this point is never retried onto
    /// plain HTTP.
    #[error("tls handshake with {addr} (verifying the name {name:?}): {source}")]
    Tls {
        addr: String,
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[error("tls client for {addr}: {source}")]
    TlsConfig {
        addr: String,
        #[source]
        source: crate::tls::Error,
    },
}

/// One wagond replica, addressed by its stable per-pod DNS name.
///
/// `tls` is `None` for a cluster whose pods serve plain HTTP, which is the
/// default and which keeps the pre-TLS code path byte for byte. When it is
/// set, every node in a reconcile pass shares one [`Tls`] — equality below is
/// therefore identity of that shared client, not a comparison of settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub host: String,
    pub port: i32,
    pub tls: Option<Arc<Tls>>,
}

impl Node {
    /// The per-pod name a StatefulSet gives ordinal `n`.
    ///
    /// Deliberately not fully qualified: `cluster.local` is only the usual
    /// cluster domain, not a guaranteed one. The short form costs two failed
    /// lookups against the pod's search list before the right one, which is
    /// a fair price for not hard-coding somebody else's DNS suffix.
    pub fn pod(sts_name: &str, ordinal: i32, headless: &str, namespace: &str, port: i32) -> Node {
        Node::named(&format!("{sts_name}-{ordinal}"), headless, namespace, port)
    }

    /// The same address, for a pod we know by name rather than by ordinal.
    ///
    /// Failover works from the node ids written in an index's placement, and
    /// a wagond node's id defaults to its hostname — which in a StatefulSet is
    /// the pod name. So a name out of the placement is a pod name, and this
    /// turns it back into an address.
    pub fn named(pod: &str, headless: &str, namespace: &str, port: i32) -> Node {
        Node {
            host: format!("{pod}.{headless}.{namespace}.svc"),
            port,
            tls: None,
        }
    }

    /// Speak HTTPS to this node, with the pass's shared client.
    ///
    /// A builder rather than another argument on `pod`/`named` so that the
    /// plain-HTTP constructors keep the shape they had, and so that a caller
    /// that forgets this gets a working plain-HTTP node rather than a
    /// compile error it would be tempted to silence with `None`.
    pub fn with_tls(mut self, tls: Option<Arc<Tls>>) -> Node {
        self.tls = tls;
        self
    }

    fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Is this replica serving? `/readyz` is 503 while it restores a snapshot
    /// and replays the log, which is exactly when we should leave it alone.
    pub async fn ready(&self) -> Result<bool, Error> {
        let (status, _) = self.send("GET", "/readyz", None, REQUEST_TIMEOUT).await?;
        Ok(status.is_success())
    }

    /// `PUT /v1/indices/{name}` with the declared schema.
    pub async fn put_index(&self, index: &IndexSpec) -> Result<Outcome, Error> {
        let path = format!("/v1/indices/{}", index.name);
        let body = Bytes::from(index.schema.clone().into_bytes());
        let (status, body) = self.send("PUT", &path, Some(body), REQUEST_TIMEOUT).await?;

        Ok(match status.as_u16() {
            201 => Outcome::Created,
            200 => Outcome::Unchanged,
            // Everything else in the 4xx range is the same shape of problem:
            // the request as written will never succeed. A 409 is the schema
            // conflict; a 400 is a schema wagond will not parse; a 403 is
            // missing credentials. Retrying any of them is pure noise until a
            // human changes something.
            s if (400..500).contains(&s) => Outcome::Refused {
                status: s,
                message: error_message(&body),
            },
            // 5xx is wagond having a bad time, which may well pass.
            s => {
                return Err(Error::Server {
                    addr: self.addr(),
                    path,
                    status: s,
                    body: error_message(&body),
                })
            }
        })
    }

    /// `GET /v1/indices/{name}`, for the placement wagond is actually running.
    ///
    /// The operator will not move leadership on the strength of the CRD
    /// alone. The CRD says what someone asked for; this says what the engine
    /// read off disk at boot, which is the thing a promotion would act on.
    pub async fn placement(&self, index: &str) -> Result<LivePlacement, Error> {
        let path = format!("/v1/indices/{index}");
        let (status, body) = self.send("GET", &path, None, REQUEST_TIMEOUT).await?;
        if status.as_u16() == 404 {
            return Ok(LivePlacement::Absent);
        }
        if !status.is_success() {
            return Err(Error::Server {
                addr: self.addr(),
                path,
                status: status.as_u16(),
                body: error_message(&body),
            });
        }
        #[derive(serde::Deserialize)]
        struct IndexInfo {
            schema: SchemaPart,
        }
        // Only the two fields placement depends on. Deserialising the whole
        // schema would tie the operator to every field the engine adds.
        #[derive(serde::Deserialize)]
        struct SchemaPart {
            #[serde(default)]
            shard_nodes: Option<Placement>,
        }
        let parsed: IndexInfo = serde_json::from_slice(&body).map_err(|source| Error::Body {
            addr: self.addr(),
            path,
            source,
        })?;
        Ok(LivePlacement::Known(parsed.schema.shard_nodes))
    }

    /// `POST /v1/_cluster/promote`: make *this* node the leader of a shard.
    ///
    /// `force` is never set by the operator and there is no parameter for it
    /// here. A 409 means wagond can still reach the current leader, which
    /// means the thing the operator believed — that the leader is gone — is
    /// not true from the engine's point of view. Overriding the engine on
    /// that question is how an index ends up with two leaders.
    pub async fn promote(&self, index: &str, shard: u32) -> Result<Promoted, Error> {
        let path = "/v1/_cluster/promote";
        let body = serde_json::json!({ "index": index, "shard": shard, "force": false });
        let body = Bytes::from(serde_json::to_vec(&body).expect("a json object serialises"));
        let (status, body) = self.send("POST", path, Some(body), REQUEST_TIMEOUT).await?;

        if (400..500).contains(&status.as_u16()) {
            return Ok(Promoted::Refused {
                status: status.as_u16(),
                message: error_message(&body),
            });
        }
        if !status.is_success() {
            return Err(Error::Server {
                addr: self.addr(),
                path: path.to_string(),
                status: status.as_u16(),
                body: error_message(&body),
            });
        }
        let parsed: PromoteResponse =
            serde_json::from_slice(&body).map_err(|source| Error::Body {
                addr: self.addr(),
                path: path.to_string(),
                source,
            })?;
        Ok(Promoted::Done(parsed))
    }

    /// `POST /v1/_snapshot`. Returns the snapshot id wagond assigned.
    pub async fn snapshot(&self) -> Result<String, Error> {
        let path = "/v1/_snapshot";
        let (status, body) = self.send("POST", path, None, SNAPSHOT_TIMEOUT).await?;
        if !status.is_success() {
            return Err(Error::Server {
                addr: self.addr(),
                path: path.to_string(),
                status: status.as_u16(),
                body: error_message(&body),
            });
        }
        #[derive(serde::Deserialize)]
        struct SnapshotResponse {
            snapshot: String,
        }
        let parsed: SnapshotResponse =
            serde_json::from_slice(&body).map_err(|source| Error::Body {
                addr: self.addr(),
                path: path.to_string(),
                source,
            })?;
        Ok(parsed.snapshot)
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
        timeout: Duration,
    ) -> Result<(StatusCode, Bytes), Error> {
        let addr = self.addr();
        match tokio::time::timeout(timeout, self.send_inner(method, path, body)).await {
            Ok(result) => result,
            Err(_) => Err(Error::Timeout { addr, timeout }),
        }
    }

    /// Open the connection, then do the exchange on it.
    ///
    /// The split exists because a TLS stream and a plain one are different
    /// types, and the alternative to a generic `exchange` is either a boxed
    /// trait object on every request or two copies of the request-building
    /// code that can drift apart. The branch below is the *entire* difference
    /// between http and https in this client.
    async fn send_inner(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes), Error> {
        let addr = self.addr();
        let stream = TcpStream::connect(&addr)
            .await
            .map_err(|source| Error::Connect {
                addr: addr.clone(),
                source,
            })?;

        match &self.tls {
            None => {
                self.exchange(TokioIo::new(stream), method, path, body)
                    .await
            }
            Some(tls) => {
                // The name checked against the certificate's SANs, and the
                // name sent in SNI. Resolved here rather than at build time
                // because it depends on the node.
                let name = tls
                    .name_for(&self.host)
                    .map_err(|source| Error::TlsConfig {
                        addr: addr.clone(),
                        source,
                    })?;
                let shown = tls.name_str(&self.host).to_string();
                let stream = tls
                    .connector()
                    .connect(name, stream)
                    .await
                    .map_err(|source| {
                        // rustls' own words land in this `io::Error`
                        // ("invalid peer certificate: UnknownIssuer",
                        // "certificate not valid for name ..."). They are the
                        // whole diagnosis, so they are not reworded.
                        Error::Tls {
                            addr: addr.clone(),
                            name: shown,
                            source,
                        }
                    })?;
                self.exchange(TokioIo::new(stream), method, path, body)
                    .await
            }
        }
    }

    /// One HTTP/1 request and response over an already-open stream.
    async fn exchange<I>(
        &self,
        io: I,
        method: &str,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes), Error>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        let addr = self.addr();
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|source| Error::Http {
                    addr: addr.clone(),
                    source,
                })?;

        // The connection task owns the socket. It ends when the response is
        // done; a logged error here is the only way a half-read response
        // shows up as anything other than a truncated body.
        let logged = addr.clone();
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!(addr = %logged, error = %e, "wagond connection closed");
            }
        });

        let has_body = body.is_some();
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            // HTTP/1.1 requires it, and hyper's low-level client does not add
            // it for us the way a high-level one would.
            .header(hyper::header::HOST, &addr);
        if has_body {
            request = request.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(Full::new(body.unwrap_or_default()))
            .expect("a request built from a method and a path is always valid");

        let response = sender
            .send_request(request)
            .await
            .map_err(|source| Error::Http {
                addr: addr.clone(),
                source,
            })?;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|source| Error::Http { addr, source })?
            .to_bytes();
        Ok((status, bytes))
    }
}

/// Where each shard of an index lives, exactly as a wagond schema spells it.
///
/// Two shapes because the engine has two: `["a","b"]` is one node per shard
/// and no second copy, `[["a","b"],["b","a"]]` is two copies of each shard
/// with the leader first. The operator reads both and only ever acts on the
/// second — a shard with one copy has nowhere to fail over to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Placement {
    /// One node per shard, in shard order.
    Single(Vec<String>),
    /// Every copy of each shard, the leader first.
    Replicated(Vec<Vec<String>>),
}

impl Placement {
    /// How many shards this placement describes.
    pub fn shards(&self) -> usize {
        match self {
            Placement::Single(v) => v.len(),
            Placement::Replicated(v) => v.len(),
        }
    }

    /// Every node holding a copy of this shard, the leader first. Empty if
    /// the shard is out of range.
    pub fn copies(&self, shard: usize) -> &[String] {
        match self {
            Placement::Single(v) => v.get(shard).map(std::slice::from_ref).unwrap_or(&[]),
            Placement::Replicated(v) => v.get(shard).map(Vec::as_slice).unwrap_or(&[]),
        }
    }

    /// Every node named anywhere in the placement, deduplicated, in the order
    /// they first appear.
    pub fn nodes(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for shard in 0..self.shards() {
            for node in self.copies(shard) {
                if !out.contains(&node.as_str()) {
                    out.push(node);
                }
            }
        }
        out
    }
}

/// What wagond says about an index's placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LivePlacement {
    /// The index exists. `None` means its schema names no nodes, which is the
    /// single-machine case: every shard belongs to whoever opened it.
    Known(Option<Placement>),
    /// wagond does not have this index. Usually it has not been created yet.
    Absent,
}

/// One shard wagond promoted, and the leadership epoch it now carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedShard {
    pub index: String,
    pub shard: u32,
    #[serde(default)]
    pub epoch: Option<u64>,
}

/// One shard wagond declined to promote, in its own words. A shard this node
/// already leads arrives here, which is what makes the call idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedShard {
    pub index: String,
    pub shard: u32,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteResponse {
    #[serde(default)]
    pub promoted: Vec<PromotedShard>,
    #[serde(default)]
    pub skipped: Vec<SkippedShard>,
}

/// What a `POST /v1/_cluster/promote` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Promoted {
    /// wagond answered. The shard may still be in `skipped` — most often
    /// because this node already led it.
    Done(PromoteResponse),
    /// A 4xx. 409 is the one that matters: wagond can reach the current
    /// leader, so promoting here would make a second one.
    Refused { status: u16, message: String },
}

/// What a `PUT /v1/indices/{name}` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 201: the index did not exist and now does.
    Created,
    /// 200: it already existed with exactly this schema, and wagond did
    /// nothing. This is the steady state, reached on every pass after the
    /// first.
    Unchanged,
    /// A 4xx. The request will fail the same way next time.
    Refused { status: u16, message: String },
}

/// wagond's error envelope is `{"error":{"type":..,"message":..}}`. Anything
/// else gets passed through as it arrived rather than replaced with a guess.
fn error_message(body: &Bytes) -> String {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: Detail,
    }
    #[derive(serde::Deserialize)]
    struct Detail {
        message: String,
    }
    match serde_json::from_slice::<Envelope>(body) {
        Ok(e) => e.error.message,
        Err(_) => String::from_utf8_lossy(body).trim().to_string(),
    }
}

/// What one pass of index reconciliation did, across every replica.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Replicas that were serving and that we talked to.
    pub nodes_applied: usize,
    /// Replicas that answered `/readyz` with a 503. Normal during a rollout.
    pub nodes_not_ready: usize,
    /// Replicas we could not reach at all, with the reason.
    pub unreachable: Vec<String>,
    /// Schemas wagond accepted, counted once per replica. A cluster of three
    /// with two declared indices reaches six in the steady state, every pass.
    pub accepted: usize,
    /// Indices created somewhere in this pass.
    pub created: Vec<String>,
    /// Indices wagond refused, with its own words. These do not resolve on
    /// their own.
    pub refused: Vec<String>,
}

/// Make the declared indices exist on every replica that is serving.
///
/// # What happens when a declared index exists with a different schema
///
/// wagond answers 409: an index's schema describes documents that are already
/// written, so changing it in place would be a guess about what those
/// documents mean. The operator does the only safe thing with that answer,
/// which is to stop and say so:
///
/// - it does **not** delete and recreate the index. That is a one-line change
///   here and a total loss of the data there, triggered by an edit to a YAML
///   field that reads like a declaration of intent rather than a demolition
///   order;
/// - it does **not** keep retrying. The 409 is deterministic. Retrying it on
///   the error backoff would mean four identical failures a minute, for days,
///   burying every other line in the operator's logs under a problem only a
///   human can fix;
/// - it records the conflict in [`Report::refused`], which the controller
///   turns into an `IndicesReconciled=False` condition naming the index and
///   quoting wagond. `kubectl describe wagoncluster` then says what is wrong,
///   and the pass requeues on the ordinary five-minute cadence like any other.
///
/// Resolving it is a human decision between three real options — change the
/// spec back, pick a new index name, or delete the index knowing what that
/// costs — and the operator is not in a position to pick one.
///
/// A refused index is skipped on the remaining replicas in the same pass. The
/// answer will be the same, and one line in the condition is more useful than
/// the same line once per pod.
pub async fn reconcile_indices(indices: &[IndexSpec], nodes: &[Node]) -> Report {
    let mut report = Report::default();
    if indices.is_empty() {
        return report;
    }

    let mut refused: Vec<&str> = Vec::new();

    for node in nodes {
        match node.ready().await {
            Ok(true) => {}
            Ok(false) => {
                report.nodes_not_ready += 1;
                continue;
            }
            Err(e) => {
                report.unreachable.push(e.to_string());
                continue;
            }
        }

        let mut talked = false;
        for index in indices {
            if refused.contains(&index.name.as_str()) {
                continue;
            }
            match node.put_index(index).await {
                Ok(Outcome::Created) => {
                    talked = true;
                    report.accepted += 1;
                    if !report.created.contains(&index.name) {
                        report.created.push(index.name.clone());
                    }
                }
                Ok(Outcome::Unchanged) => {
                    talked = true;
                    report.accepted += 1;
                }
                Ok(Outcome::Refused { status, message }) => {
                    talked = true;
                    refused.push(&index.name);
                    report
                        .refused
                        .push(format!("{} ({status}): {message}", index.name));
                }
                Err(e) => {
                    report.unreachable.push(e.to_string());
                    // Whatever is wrong with this pod will be wrong for the
                    // next index too.
                    break;
                }
            }
        }
        if talked {
            report.nodes_applied += 1;
        }
    }

    report
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper::{Response, StatusCode};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::net::TcpListener;

    use crate::tls::{CaBundle, Tls};

    /// A stand-in wagond: answers from a canned table keyed by path, and counts
    /// what it was asked. Enough to drive every branch of the client without a
    /// cluster or a real engine.
    pub(crate) struct Stub {
        pub node: Node,
        pub calls: Arc<AtomicUsize>,
    }

    type Routes = Vec<(&'static str, StatusCode, &'static str)>;

    /// The canned-answer service, shared by the plain and the TLS stub so
    /// that "it works over TLS" cannot quietly mean "it works against a
    /// different server".
    fn canned(
        routes: Routes,
        seen: Arc<AtomicUsize>,
    ) -> impl hyper::service::Service<
        Request<hyper::body::Incoming>,
        Response = Response<Full<Bytes>>,
        Error = Infallible,
        Future = impl Send,
    > + Clone {
        service_fn(move |req: Request<hyper::body::Incoming>| {
            let routes = routes.clone();
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::Relaxed);
                let path = req.uri().path().to_string();
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path)
                    .map(|(_, s, b)| (*s, *b))
                    .unwrap_or((StatusCode::NOT_FOUND, "{}"));
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Full::new(Bytes::from(body)))
                        .unwrap(),
                )
            }
        })
    }

    pub(crate) async fn stub(routes: Routes) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let service = canned(routes.clone(), seen.clone());
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        Stub {
            node: Node {
                host: "127.0.0.1".to_string(),
                port,
                tls: None,
            },
            calls,
        }
    }

    // ------------------------------------------------------------- tls ---
    //
    // A real TLS listener, a real handshake and a real certificate chain.
    // Nothing here stubs out rustls: the point of these tests is what rustls
    // decides, so a fake that "verifies" would test nothing at all.

    /// A private CA and one leaf certificate it issued.
    pub(crate) struct Issued {
        /// The CA certificate, i.e. what a `spec.tls.caSecret` would hold.
        pub ca_pem: Vec<u8>,
        /// The leaf the stub server presents.
        pub cert_pem: Vec<u8>,
        pub key_pem: Vec<u8>,
    }

    /// Generate a fresh CA and a leaf certificate carrying `san`.
    ///
    /// `san` is an openssl SAN entry: `IP:127.0.0.1` or
    /// `DNS:demo-0.demo-headless.search.svc`.
    ///
    /// openssl rather than rcgen, which is in neither lock file:
    /// `crates/wagon-server/src/tls.rs` already generates its test
    /// certificates this way, so this is a pattern the repository already
    /// depends on openssl for.
    ///
    /// `rsa:2048` rather than a curve for one unglamorous reason: macOS ships
    /// LibreSSL, which silently ignores `-pkeyopt ec_paramgen_curve` and
    /// emits a key with explicit curve parameters that *ring* then refuses.
    /// RSA costs about 90ms a key and behaves the same everywhere.
    pub(crate) fn issue(san: &str) -> Issued {
        let dir = scratch();
        let p = |f: &str| dir.join(f).to_str().unwrap().to_string();
        // A distinct subject per CA. Two CAs sharing one name is a real and
        // confusing thing (rustls then reports `BadSignature` rather than
        // `UnknownIssuer`, because it found a candidate anchor and only the
        // signature ruled it out) and not what these tests are about.
        static CA_SERIAL: AtomicUsize = AtomicUsize::new(0);
        let ca_subject = format!(
            "/CN=wagon operator test CA {}",
            CA_SERIAL.fetch_add(1, Ordering::Relaxed)
        );

        // A real CA: self-signed, CA:TRUE, allowed to sign certificates.
        // Deliberately not "use the leaf as its own trust anchor" — that is
        // not a shape anybody deploys, and it would let a bug in the trust
        // plumbing pass.
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            &ca_subject,
            "-addext",
            "basicConstraints=critical,CA:TRUE,pathlen:0",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout",
            &p("ca.key"),
            "-out",
            &p("ca.pem"),
        ]);

        openssl(&[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=wagond",
            "-keyout",
            &p("leaf.key"),
            "-out",
            &p("leaf.csr"),
        ]);

        std::fs::write(
            dir.join("leaf.ext"),
            format!(
                "basicConstraints=CA:FALSE\n\
                 keyUsage=critical,digitalSignature\n\
                 extendedKeyUsage=serverAuth\n\
                 subjectAltName={san}\n"
            ),
        )
        .unwrap();

        openssl(&[
            "x509",
            "-req",
            "-in",
            &p("leaf.csr"),
            "-CA",
            &p("ca.pem"),
            "-CAkey",
            &p("ca.key"),
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            &p("leaf.ext"),
            "-out",
            &p("leaf.pem"),
        ]);

        let issued = Issued {
            ca_pem: std::fs::read(dir.join("ca.pem")).unwrap(),
            cert_pem: std::fs::read(dir.join("leaf.pem")).unwrap(),
            key_pem: std::fs::read(dir.join("leaf.key")).unwrap(),
        };
        // Only ever the directory this call made, under the OS temp dir.
        let _ = std::fs::remove_dir_all(&dir);
        issued
    }

    fn scratch() -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wagon-operator-tls-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn openssl(args: &[&str]) {
        let out = std::process::Command::new("openssl")
            .args(args)
            .output()
            .expect("openssl is needed for the operator's TLS tests");
        assert!(
            out.status.success(),
            "openssl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A stand-in wagond that serves HTTPS with `certs`.
    ///
    /// The returned `Stub`'s node has no TLS client of its own: the test
    /// attaches one with [`Node::with_tls`], which is the whole point — what
    /// varies between these tests is what the *client* believes.
    pub(crate) async fn tls_stub(certs: &Issued, routes: Routes) -> Stub {
        let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&certs.cert_pem)
            .collect::<Result<_, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(&certs.key_pem).unwrap();

        let mut config = rustls::ServerConfig::builder_with_provider(crate::tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        // Exactly what wagond offers (`crates/wagon-server/src/tls.rs`): h2
        // first, http/1.1 second. A client that offers h2 can be given h2,
        // and this one cannot speak it — the accept loop below enforces that
        // rather than assuming it.
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                let service = canned(routes.clone(), seen.clone());
                tokio::spawn(async move {
                    // A refused handshake ends here, which is the server side
                    // of every "REFUSED" test below.
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    // Honour the negotiated protocol instead of serving
                    // HTTP/1 regardless. Without this the ALPN result is
                    // invisible: both ends of the test are hardcoded to
                    // HTTP/1, so a client that wrongly offered `h2` and got
                    // it would still be understood here, and `wagond` — which
                    // does switch — would not.
                    if stream.get_ref().1.alpn_protocol() != Some(b"http/1.1") {
                        return;
                    }
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        Stub {
            node: Node {
                host: "127.0.0.1".to_string(),
                port,
                tls: None,
            },
            calls,
        }
    }

    /// A client that trusts `ca_pem` and nothing else.
    fn trusting(ca_pem: &[u8], server_name: Option<&str>) -> Arc<Tls> {
        Arc::new(
            Tls::new(
                Some(CaBundle {
                    origin: "Secret search/wagond-ca key ca.crt".to_string(),
                    pem: ca_pem,
                }),
                false,
                server_name.map(str::to_string),
            )
            .unwrap(),
        )
    }

    const READY: (&str, StatusCode, &str) = ("/readyz", StatusCode::OK, r#"{"ready":true}"#);

    /// Nothing refused, nothing unreachable, nothing still starting.
    fn clean(r: &Report) -> bool {
        r.unreachable.is_empty() && r.refused.is_empty() && r.nodes_not_ready == 0
    }

    fn index(name: &str) -> IndexSpec {
        IndexSpec {
            name: name.to_string(),
            schema: r#"{"fields":[]}"#.to_string(),
        }
    }

    #[test]
    fn pod_dns_is_the_statefulset_shape() {
        let n = Node::pod("demo", 2, "demo-headless", "search", 8080);
        assert_eq!(n.host, "demo-2.demo-headless.search.svc");
        assert_eq!(n.addr(), "demo-2.demo-headless.search.svc:8080");
    }

    #[tokio::test]
    async fn a_new_index_is_created() {
        let s = stub(vec![
            ("/readyz", StatusCode::OK, r#"{"ready":true}"#),
            (
                "/v1/indices/products",
                StatusCode::CREATED,
                r#"{"acknowledged":true,"index":"products","created":true}"#,
            ),
        ])
        .await;

        let report = reconcile_indices(&[index("products")], std::slice::from_ref(&s.node)).await;
        assert!(clean(&report), "{report:?}");
        assert_eq!(report.created, vec!["products".to_string()]);
        assert_eq!(report.nodes_applied, 1);
        assert_eq!(report.accepted, 1);
    }

    #[tokio::test]
    async fn an_index_that_already_matches_is_left_alone() {
        let s = stub(vec![
            ("/readyz", StatusCode::OK, r#"{"ready":true}"#),
            (
                "/v1/indices/products",
                StatusCode::OK,
                r#"{"acknowledged":true,"index":"products","created":false}"#,
            ),
        ])
        .await;

        let report = reconcile_indices(&[index("products")], std::slice::from_ref(&s.node)).await;
        assert!(clean(&report), "{report:?}");
        assert!(
            report.created.is_empty(),
            "a 200 means wagond did nothing; we must not claim we created it"
        );
        assert_eq!(
            report.accepted, 1,
            "it is still in place, which is the point"
        );
    }

    /// The case the whole design of this module turns on. A 409 must come back
    /// as data the controller can put in a condition, not as an error that
    /// gets retried every fifteen seconds until someone notices the logs.
    #[tokio::test]
    async fn a_conflicting_schema_is_reported_not_retried() {
        let s = stub(vec![
            ("/readyz", StatusCode::OK, r#"{"ready":true}"#),
            (
                "/v1/indices/products",
                StatusCode::CONFLICT,
                r#"{"error":{"type":"already_exists","message":"index products exists with a different schema"}}"#,
            ),
        ])
        .await;

        // Two replicas, both pointed at the same stub: the second must not be
        // asked the same question.
        let nodes = vec![s.node.clone(), s.node.clone()];
        let report = reconcile_indices(&[index("products")], &nodes).await;

        assert!(!clean(&report));
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert_eq!(report.accepted, 0);
        assert!(report.refused[0].contains("different schema"), "{report:?}");
        assert!(report.refused[0].contains("409"), "{report:?}");
        // Two /readyz, one PUT. The second replica's PUT was skipped.
        assert_eq!(s.calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_replaying_replica_is_skipped_rather_than_written_to() {
        let s = stub(vec![(
            "/readyz",
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"ready":false}"#,
        )])
        .await;

        let report = reconcile_indices(&[index("products")], std::slice::from_ref(&s.node)).await;
        assert_eq!(report.nodes_not_ready, 1);
        assert_eq!(report.nodes_applied, 0);
        assert!(report.refused.is_empty());
        assert_eq!(s.calls.load(Ordering::Relaxed), 1, "no PUT was attempted");
    }

    #[tokio::test]
    async fn an_unreachable_replica_is_reported_and_the_rest_go_on() {
        let s = stub(vec![
            ("/readyz", StatusCode::OK, r#"{"ready":true}"#),
            (
                "/v1/indices/products",
                StatusCode::CREATED,
                r#"{"acknowledged":true}"#,
            ),
        ])
        .await;

        let dead = Node {
            host: "127.0.0.1".to_string(),
            // Nothing is listening here, and a refused connection is instant.
            port: 1,
            tls: None,
        };
        let report = reconcile_indices(&[index("products")], &[dead, s.node.clone()]).await;

        assert_eq!(report.unreachable.len(), 1, "{report:?}");
        assert_eq!(report.nodes_applied, 1, "the live replica was still done");
        assert_eq!(report.created, vec!["products".to_string()]);
    }

    #[tokio::test]
    async fn declaring_no_indices_makes_no_requests() {
        let s = stub(vec![("/readyz", StatusCode::OK, "{}")]).await;
        let report = reconcile_indices(&[], std::slice::from_ref(&s.node)).await;
        assert!(clean(&report));
        assert_eq!(s.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn snapshot_returns_the_id_wagond_assigned() {
        let s = stub(vec![(
            "/v1/_snapshot",
            StatusCode::OK,
            r#"{"snapshot":"snap-00000000000000000003-1765000000000"}"#,
        )])
        .await;
        let id = s.node.snapshot().await.unwrap();
        assert_eq!(id, "snap-00000000000000000003-1765000000000");
    }

    #[tokio::test]
    async fn a_failed_snapshot_is_an_error_with_wagonds_own_words() {
        let s = stub(vec![(
            "/v1/_snapshot",
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"type":"internal","message":"no stores attached"}}"#,
        )])
        .await;
        let err = s.node.snapshot().await.unwrap_err().to_string();
        assert!(err.contains("no stores attached"), "{err}");
    }

    // ---------------------------------------------------------- promotion ---

    #[tokio::test]
    async fn a_promotion_reports_the_shard_and_the_epoch_wagond_assigned() {
        let s = stub(vec![(
            "/v1/_cluster/promote",
            StatusCode::OK,
            r#"{"promoted":[{"index":"posts","shard":2,"epoch":3}],"skipped":[]}"#,
        )])
        .await;

        let Promoted::Done(response) = s.node.promote("posts", 2).await.unwrap() else {
            panic!("expected wagond to answer");
        };
        assert_eq!(response.promoted.len(), 1);
        assert_eq!(response.promoted[0].index, "posts");
        assert_eq!(response.promoted[0].shard, 2);
        assert_eq!(response.promoted[0].epoch, Some(3));
    }

    /// The call has to be repeatable, because the operator will repeat it:
    /// a shard stays promoted for as long as its original leader is gone,
    /// and every pass in between sees the same situation.
    #[tokio::test]
    async fn promoting_a_shard_this_node_already_leads_is_a_skip_not_an_error() {
        let s = stub(vec![(
            "/v1/_cluster/promote",
            StatusCode::OK,
            r#"{"promoted":[],"skipped":[{"index":"posts","shard":2,"reason":"this node already leads shard 2"}]}"#,
        )])
        .await;

        let Promoted::Done(response) = s.node.promote("posts", 2).await.unwrap() else {
            panic!("expected wagond to answer");
        };
        assert!(response.promoted.is_empty());
        assert_eq!(response.skipped.len(), 1);
        assert!(response.skipped[0].reason.contains("already leads"));
    }

    /// The whole reason promotion is dangerous. A 409 must come back as
    /// something the operator reports, never as an error it retries and
    /// never as something it escalates by setting force.
    #[tokio::test]
    async fn a_409_is_a_refusal_to_report_not_an_error_to_retry() {
        let s = stub(vec![(
            "/v1/_cluster/promote",
            StatusCode::CONFLICT,
            r#"{"error":{"type":"conflict","message":"the current leader demo-0 is reachable"}}"#,
        )])
        .await;

        match s.node.promote("posts", 2).await.unwrap() {
            Promoted::Refused { status, message } => {
                assert_eq!(status, 409);
                assert!(message.contains("reachable"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_promote_request_never_asks_for_force() {
        use std::sync::Mutex;

        let seen: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
        let recorded = seen.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                let recorded = recorded.clone();
                async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    *recorded.lock().unwrap() = serde_json::from_slice(&body).ok();
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(Bytes::from(r#"{"promoted":[],"skipped":[]}"#)))
                            .unwrap(),
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });

        let node = Node {
            host: "127.0.0.1".into(),
            port,
            tls: None,
        };
        node.promote("posts", 1).await.unwrap();

        let body = seen.lock().unwrap().clone().expect("a request body");
        assert_eq!(body["index"], "posts");
        assert_eq!(body["shard"], 1);
        assert_eq!(
            body["force"], false,
            "the operator must never override wagond's own view of whether the leader is gone"
        );
    }

    // ---------------------------------------------------------- placement ---

    #[tokio::test]
    async fn the_live_placement_is_read_off_the_running_schema() {
        let s = stub(vec![(
            "/v1/indices/posts",
            StatusCode::OK,
            r#"{"schema":{"name":"posts","shards":2,"shard_nodes":[["demo-0","demo-1"],["demo-1","demo-0"]]},"stats":{}}"#,
        )])
        .await;

        let live = s.node.placement("posts").await.unwrap();
        assert_eq!(
            live,
            LivePlacement::Known(Some(Placement::Replicated(vec![
                vec!["demo-0".into(), "demo-1".into()],
                vec!["demo-1".into(), "demo-0".into()],
            ])))
        );
    }

    #[tokio::test]
    async fn an_index_wagond_does_not_have_is_absent_not_an_error() {
        let s = stub(vec![(
            "/v1/indices/posts",
            StatusCode::NOT_FOUND,
            r#"{"error":{"type":"not_found","message":"no index posts"}}"#,
        )])
        .await;
        assert_eq!(
            s.node.placement("posts").await.unwrap(),
            LivePlacement::Absent
        );
    }

    #[tokio::test]
    async fn a_schema_naming_no_nodes_is_known_and_unplaced() {
        let s = stub(vec![(
            "/v1/indices/posts",
            StatusCode::OK,
            r#"{"schema":{"name":"posts","shards":1},"stats":{}}"#,
        )])
        .await;
        assert_eq!(
            s.node.placement("posts").await.unwrap(),
            LivePlacement::Known(None)
        );
    }

    #[test]
    fn a_pod_name_becomes_the_address_the_placement_implies() {
        let n = Node::named("demo-2", "demo-headless", "search", 8080);
        assert_eq!(n.host, "demo-2.demo-headless.search.svc");
        assert_eq!(
            n.host,
            Node::pod("demo", 2, "demo-headless", "search", 8080).host
        );
    }

    #[test]
    fn a_non_json_error_body_is_passed_through_as_it_arrived() {
        let raw = Bytes::from_static(b"  502 Bad Gateway\n");
        assert_eq!(error_message(&raw), "502 Bad Gateway");
    }

    // --------------------------------------------------------- tls, end to end ---

    /// The plain path, stated as its own test rather than left implied by the
    /// others. A cluster that does not serve TLS must behave exactly as it
    /// did before this client learned how to.
    #[tokio::test]
    async fn a_plain_http_cluster_still_works() {
        let s = stub(vec![
            READY,
            (
                "/v1/indices/products",
                StatusCode::CREATED,
                r#"{"acknowledged":true,"index":"products","created":true}"#,
            ),
        ])
        .await;
        assert!(s.node.tls.is_none(), "no TLS client, no TLS");
        assert!(s.node.ready().await.unwrap());
        assert!(matches!(
            s.node.put_index(&index("products")).await.unwrap(),
            Outcome::Created
        ));
    }

    /// A request over TLS succeeds, verified against the address dialled.
    ///
    /// The certificate carries `IP:127.0.0.1`, no `serverName` override is
    /// set, and the client therefore checks the certificate against the same
    /// address it connected to. That is the default policy, exercised end to
    /// end: real handshake, real chain to the CA in the bundle, real
    /// request and response on top.
    #[tokio::test]
    async fn a_request_over_tls_succeeds() {
        let certs = issue("IP:127.0.0.1");
        let s = tls_stub(
            &certs,
            vec![
                READY,
                (
                    "/v1/indices/products",
                    StatusCode::CREATED,
                    r#"{"acknowledged":true,"index":"products","created":true}"#,
                ),
            ],
        )
        .await;
        let node = s.node.clone().with_tls(Some(trusting(&certs.ca_pem, None)));

        assert!(node.ready().await.unwrap(), "/readyz over TLS");
        assert!(matches!(
            node.put_index(&index("products")).await.unwrap(),
            Outcome::Created
        ));
        assert_eq!(s.calls.load(Ordering::Relaxed), 2);
    }

    /// Reconciliation, snapshots and failover all go through `send`, so one
    /// of the higher-level calls over TLS is worth having: it proves the
    /// whole stack and not just `/readyz`.
    #[tokio::test]
    async fn index_reconciliation_works_over_tls() {
        let certs = issue("IP:127.0.0.1");
        let s = tls_stub(
            &certs,
            vec![
                READY,
                (
                    "/v1/indices/products",
                    StatusCode::OK,
                    r#"{"acknowledged":true,"index":"products","created":false}"#,
                ),
            ],
        )
        .await;
        let node = s.node.clone().with_tls(Some(trusting(&certs.ca_pem, None)));

        let report = reconcile_indices(&[index("products")], &[node]).await;
        assert!(clean(&report), "{report:?}");
        assert_eq!(report.accepted, 1);
    }

    /// **The important one.** A certificate from a CA the operator does not
    /// trust must be refused, not accepted with a shrug.
    ///
    /// The server's chain is perfectly well-formed and its name matches; the
    /// only thing wrong with it is that a different CA issued it. A client
    /// that takes this is strictly worse than one that speaks cleartext,
    /// because it looks encrypted in the dashboards.
    #[tokio::test]
    async fn an_untrusted_certificate_is_refused() {
        let server = issue("IP:127.0.0.1");
        let somebody_else = issue("IP:127.0.0.1");
        let s = tls_stub(&server, vec![READY]).await;

        let node = s
            .node
            .clone()
            .with_tls(Some(trusting(&somebody_else.ca_pem, None)));

        let err = node.ready().await.expect_err("an unknown issuer must fail");
        assert!(
            matches!(err, Error::Tls { .. }),
            "expected a TLS error, got {err:?}"
        );
        let said = err.to_string();
        assert!(
            said.contains("invalid peer certificate") && said.contains("UnknownIssuer"),
            "the message should say what rustls objected to: {said}"
        );
        assert_eq!(
            s.calls.load(Ordering::Relaxed),
            0,
            "the request must never reach the server"
        );
    }

    /// The other half of question 3: the CA is right, the name is not.
    ///
    /// A certificate issued for somewhere else does not become acceptable
    /// because its issuer is trusted. The supported fix is `serverName`
    /// below, not switching verification off.
    #[tokio::test]
    async fn a_certificate_that_does_not_cover_the_address_is_refused() {
        let certs = issue("DNS:somewhere-else.example");
        let s = tls_stub(&certs, vec![READY]).await;
        let node = s.node.clone().with_tls(Some(trusting(&certs.ca_pem, None)));

        let err = node.ready().await.expect_err("a name mismatch must fail");
        let said = err.to_string();
        assert!(
            said.contains("certificate not valid for name")
                && said.contains("somewhere-else.example"),
            "expected a name mismatch naming both sides, got {said}"
        );
        assert_eq!(s.calls.load(Ordering::Relaxed), 0);
    }

    /// `spec.tls.serverName`: verify against a name of the user's choosing,
    /// with everything else still enforced.
    ///
    /// The address is `127.0.0.1` and the certificate covers only the per-pod
    /// DNS name a StatefulSet would give the pod, which is the real shape of
    /// a cert-manager certificate issued for the headless Service.
    #[tokio::test]
    async fn server_name_lets_a_certificate_for_the_pod_dns_name_be_used() {
        let certs = issue("DNS:demo-0.demo-headless.search.svc");
        let s = tls_stub(&certs, vec![READY]).await;

        let node = s.node.clone().with_tls(Some(trusting(
            &certs.ca_pem,
            Some("demo-0.demo-headless.search.svc"),
        )));
        assert!(node.ready().await.unwrap());

        // And it is still verification: the same override against a
        // certificate from an untrusted CA is refused.
        let rogue = issue("DNS:demo-0.demo-headless.search.svc");
        let node = s.node.clone().with_tls(Some(trusting(
            &rogue.ca_pem,
            Some("demo-0.demo-headless.search.svc"),
        )));
        assert!(
            node.ready().await.is_err(),
            "serverName must not weaken the chain check"
        );
    }

    /// `spec.tls.insecureSkipVerify` does what it says, and is the only way
    /// to get the certificate above accepted.
    ///
    /// Paired deliberately with `an_untrusted_certificate_is_refused`: same
    /// server, same wrong CA, one field different. If this test ever passes
    /// while that one also passes with verification on, the opt-out has
    /// stopped being an opt-out.
    #[tokio::test]
    async fn insecure_skip_verify_is_the_only_way_to_accept_an_untrusted_certificate() {
        let server = issue("DNS:not.even.close");
        let somebody_else = issue("IP:127.0.0.1");
        let s = tls_stub(&server, vec![READY]).await;

        let insecure = Arc::new(
            Tls::new(
                Some(CaBundle {
                    origin: "Secret search/wagond-ca key ca.crt".to_string(),
                    pem: &somebody_else.ca_pem,
                }),
                true,
                None,
            )
            .unwrap(),
        );
        let node = s.node.clone().with_tls(Some(insecure));
        assert!(
            node.ready().await.unwrap(),
            "insecureSkipVerify must accept a wrong issuer and a wrong name"
        );
    }

    /// A plain-HTTP client against a TLS listener fails rather than half
    /// working. This is what a mixed cluster looks like when `serves_tls`
    /// and the pods disagree, and it is the reason the operator derives the
    /// scheme from the same field that configures wagond.
    #[tokio::test]
    async fn a_plain_client_against_a_tls_listener_does_not_quietly_work() {
        let certs = issue("IP:127.0.0.1");
        let s = tls_stub(&certs, vec![READY]).await;
        assert!(
            s.node.ready().await.is_err(),
            "cleartext to a TLS port must not look like success"
        );
    }
}
