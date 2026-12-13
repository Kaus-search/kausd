//! Talking to the kausd pods the operator manages.
//!
//! Two jobs live here: applying `spec.indices` to each replica, and asking a
//! replica to take a snapshot. Both are plain HTTP/1 to a pod on the cluster
//! network, one connection per request. No pooling: the operator makes a
//! handful of requests every few minutes, and a pooled connection to a pod
//! that is being rolled is a connection that is about to break anyway.
//!
//! # Why every replica, and not just the leader
//!
//! Creating an index in kausd is **not** an event on the write log — the
//! engine writes `schemas/{name}.json` next to the data and reads it back at
//! boot (see `create_index` in `crates/kaus-api/src/tantivy_engine/mod.rs`).
//! So an index created on replica 0 alone does not reach the followers over
//! the log; they learn about it only when they next restore a snapshot that
//! contains it, and until then they reject the replicated writes for it.
//! Applying the declared schema to every replica is therefore not belt and
//! braces, it is the only thing that works.
//!
//! The PUT is safe to repeat: kausd answers an identical schema with 200 and
//! does no work at all — the comparison is in memory and writes nothing. A
//! *different* schema is a 409, which is the whole subject of
//! [`Outcome::Refused`].

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tracing::debug;

use crate::crd::IndexSpec;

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
}

/// One kausd replica, addressed by its stable per-pod DNS name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub host: String,
    pub port: i32,
}

impl Node {
    /// The per-pod name a StatefulSet gives ordinal `n`.
    ///
    /// Deliberately not fully qualified: `cluster.local` is only the usual
    /// cluster domain, not a guaranteed one. The short form costs two failed
    /// lookups against the pod's search list before the right one, which is
    /// a fair price for not hard-coding somebody else's DNS suffix.
    pub fn pod(sts_name: &str, ordinal: i32, headless: &str, namespace: &str, port: i32) -> Node {
        Node {
            host: format!("{sts_name}-{ordinal}.{headless}.{namespace}.svc"),
            port,
        }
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
            // conflict; a 400 is a schema kausd will not parse; a 403 is
            // missing credentials. Retrying any of them is pure noise until a
            // human changes something.
            s if (400..500).contains(&s) => Outcome::Refused {
                status: s,
                message: error_message(&body),
            },
            // 5xx is kausd having a bad time, which may well pass.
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

    /// `POST /v1/_snapshot`. Returns the snapshot id kausd assigned.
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

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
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
                debug!(addr = %logged, error = %e, "kausd connection closed");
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

/// What a `PUT /v1/indices/{name}` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 201: the index did not exist and now does.
    Created,
    /// 200: it already existed with exactly this schema, and kausd did
    /// nothing. This is the steady state, reached on every pass after the
    /// first.
    Unchanged,
    /// A 4xx. The request will fail the same way next time.
    Refused { status: u16, message: String },
}

/// kausd's error envelope is `{"error":{"type":..,"message":..}}`. Anything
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
    /// Schemas kausd accepted, counted once per replica. A cluster of three
    /// with two declared indices reaches six in the steady state, every pass.
    pub accepted: usize,
    /// Indices created somewhere in this pass.
    pub created: Vec<String>,
    /// Indices kausd refused, with its own words. These do not resolve on
    /// their own.
    pub refused: Vec<String>,
}

/// Make the declared indices exist on every replica that is serving.
///
/// # What happens when a declared index exists with a different schema
///
/// kausd answers 409: an index's schema describes documents that are already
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
///   quoting kausd. `kubectl describe kauscluster` then says what is wrong,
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
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper::{Response, StatusCode};
    use tokio::net::TcpListener;

    /// A stand-in kausd: answers from a canned table keyed by path, and counts
    /// what it was asked. Enough to drive every branch of the client without a
    /// cluster or a real engine.
    struct Stub {
        node: Node,
        calls: Arc<AtomicUsize>,
    }

    async fn stub(routes: Vec<(&'static str, StatusCode, &'static str)>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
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
                    });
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
            },
            calls,
        }
    }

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
            "a 200 means kausd did nothing; we must not claim we created it"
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
    async fn snapshot_returns_the_id_kausd_assigned() {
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
    async fn a_failed_snapshot_is_an_error_with_kausds_own_words() {
        let s = stub(vec![(
            "/v1/_snapshot",
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"type":"internal","message":"no stores attached"}}"#,
        )])
        .await;
        let err = s.node.snapshot().await.unwrap_err().to_string();
        assert!(err.contains("no stores attached"), "{err}");
    }

    #[test]
    fn a_non_json_error_body_is_passed_through_as_it_arrived() {
        let raw = Bytes::from_static(b"  502 Bad Gateway\n");
        assert_eq!(error_message(&raw), "502 Bad Gateway");
    }
}
