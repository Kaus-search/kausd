//! The operator's own `/healthz`, `/readyz` and `/metrics`.
//!
//! The managed wagond pods have had probes from the start — `/readyz` for
//! readiness and startup, `/healthz` for liveness, see `resources.rs`. The
//! operator itself had none, because it served no HTTP at all: if its
//! reconcile loop wedged, nothing noticed. This is the small listener that
//! fixes that.
//!
//! The metrics are hand-rolled rather than taken from a metrics crate. There
//! are nine numbers, they are all monotonic counters or a flag, and the
//! Prometheus text format for that is twenty lines of `writeln!`. A registry,
//! a recorder and an exporter to produce the same twenty lines is not a trade
//! worth making in a binary whose whole point is to be boring.
//!
//! There are no histograms for the same reason: a bucketed reconcile-duration
//! histogram needs bucket bounds chosen in advance and defended later. The
//! `_sum`/`_count` pair below gives you the mean, which is what anyone
//! actually looks at first, and leaves the p99 question honestly unanswered
//! rather than answered with made-up buckets.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper::{Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

/// Everything the operator counts about itself.
///
/// `Relaxed` throughout: these are counters read by a scrape, not values any
/// decision is made on, and the ordering between two of them has never been
/// interesting.
#[derive(Debug, Default)]
pub struct Metrics {
    pub reconcile_total: AtomicU64,
    pub reconcile_errors_total: AtomicU64,
    pub reconcile_duration_ms_total: AtomicU64,
    pub index_applied_total: AtomicU64,
    pub index_created_total: AtomicU64,
    pub index_refused_total: AtomicU64,
    pub snapshot_triggered_total: AtomicU64,
    pub snapshot_failed_total: AtomicU64,
    pub failover_promoted_total: AtomicU64,
    pub failover_refused_total: AtomicU64,
    pub failover_blocked_total: AtomicU64,
    /// 1 while this replica holds the lease. The standby publishes 0, which
    /// is how you tell "the operator is up" from "the operator is working".
    pub leader: AtomicBool,
    /// Flipped once the controller is running. `/readyz` reads it.
    pub started: AtomicBool,
}

impl Metrics {
    pub fn new() -> Arc<Metrics> {
        Arc::new(Metrics::default())
    }

    pub fn incr(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn render(&self) -> String {
        let mut out = String::with_capacity(1024);
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let b = |f: &AtomicBool| u8::from(f.load(Ordering::Relaxed));

        counter(
            &mut out,
            "wagon_operator_reconcile_total",
            "Reconcile passes that finished, successfully or not.",
            g(&self.reconcile_total),
        );
        counter(
            &mut out,
            "wagon_operator_reconcile_errors_total",
            "Reconcile passes that returned an error.",
            g(&self.reconcile_errors_total),
        );
        counter(
            &mut out,
            "wagon_operator_reconcile_duration_ms_total",
            "Milliseconds spent in reconcile. Divide by reconcile_total for the mean.",
            g(&self.reconcile_duration_ms_total),
        );
        counter(
            &mut out,
            "wagon_operator_index_applied_total",
            "Declared index schemas sent to a replica and accepted.",
            g(&self.index_applied_total),
        );
        counter(
            &mut out,
            "wagon_operator_index_created_total",
            "Indices that did not exist and now do.",
            g(&self.index_created_total),
        );
        counter(
            &mut out,
            "wagon_operator_index_refused_total",
            "Declared index schemas wagond refused, nearly always a 409 against a \
             different live schema. These do not resolve on their own.",
            g(&self.index_refused_total),
        );
        counter(
            &mut out,
            "wagon_operator_snapshot_triggered_total",
            "Snapshots the operator asked a replica to take before a rollout.",
            g(&self.snapshot_triggered_total),
        );
        counter(
            &mut out,
            "wagon_operator_snapshot_failed_total",
            "Snapshot requests that failed. A rollout goes ahead regardless.",
            g(&self.snapshot_failed_total),
        );
        counter(
            &mut out,
            "wagon_operator_failover_promoted_total",
            "Shards whose leadership the operator moved to a live copy.",
            g(&self.failover_promoted_total),
        );
        counter(
            &mut out,
            "wagon_operator_failover_refused_total",
            "Promotions wagond refused or that could not be attempted. A 409 means wagond \
             can still reach the leader the operator believed was gone.",
            g(&self.failover_refused_total),
        );
        counter(
            &mut out,
            "wagon_operator_failover_blocked_total",
            "Passes where failover was enabled and the operator deliberately did nothing \
             because it could not establish the facts. A rising count means nobody is \
             reading the Failover condition.",
            g(&self.failover_blocked_total),
        );
        gauge(
            &mut out,
            "wagon_operator_leader",
            "1 if this replica holds the leader-election Lease.",
            b(&self.leader),
        );
        gauge(
            &mut out,
            "wagon_operator_up",
            "1 once the controller has started.",
            b(&self.started),
        );
        out
    }
}

fn counter(out: &mut String, name: &str, help: &str, value: u64) {
    use std::fmt::Write;
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} counter");
    let _ = writeln!(out, "{name} {value}");
}

fn gauge(out: &mut String, name: &str, help: &str, value: u8) {
    use std::fmt::Write;
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} gauge");
    let _ = writeln!(out, "{name} {value}");
}

/// Serve `/healthz`, `/readyz` and `/metrics` until `shutdown` resolves.
///
/// Binding happens before this returns, so a caller that awaits it knows the
/// port is up — which matters, because a probe that races the listener is a
/// probe that kills the pod on startup.
pub async fn serve(
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    info!(addr = %listener.local_addr()?, "serving /healthz, /readyz and /metrics");

    tokio::spawn(async move {
        tokio::pin!(shutdown);
        loop {
            let stream = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        // A single failed accept is not a reason to stop
                        // answering probes; a storm of them will show up as
                        // a storm of these lines.
                        warn!(error = %e, "accept on the metrics listener failed");
                        continue;
                    }
                },
                _ = &mut shutdown => {
                    debug!("metrics listener stopping");
                    return;
                }
            };

            let metrics = metrics.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let metrics = metrics.clone();
                    async move { Ok::<_, Infallible>(route(req.uri().path(), &metrics)) }
                });
                if let Err(e) = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    debug!(error = %e, "probe connection closed");
                }
            });
        }
    });

    Ok(())
}

/// The whole router. Three paths; a match statement is the right data
/// structure for three paths.
fn route(path: &str, metrics: &Metrics) -> Response<Full<Bytes>> {
    match path {
        // Liveness. True from the moment this listener is up, and it touches
        // nothing else on purpose: a liveness probe that depends on the
        // Kubernetes API being reachable turns an API outage into a restart
        // loop across every operator in the cluster.
        "/healthz" => text(StatusCode::OK, "ok\n"),

        // Readiness. Deliberately **not** gated on holding the lease. A
        // standby replica that is contending correctly is doing its job, and
        // reporting it NotReady for the lifetime of the deployment would make
        // a healthy pair look half-broken. Which one is working is in the
        // body and in `wagon_operator_leader`.
        "/readyz" => {
            let started = metrics.started.load(Ordering::Relaxed);
            let leader = metrics.leader.load(Ordering::Relaxed);
            let body = format!("{{\"started\":{started},\"leader\":{leader}}}\n");
            let status = if started {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            json(status, body)
        }

        "/metrics" => {
            let mut r = text(StatusCode::OK, &metrics.render());
            r.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("text/plain; version=0.0.4"),
            );
            r
        }

        _ => text(StatusCode::NOT_FOUND, "no such route\n"),
    }
}

fn text(status: StatusCode, body: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(body.to_owned())))
        .expect("a response built from a status and a string is always valid")
}

fn json(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("a response built from a status and a string is always valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wagond::Node;

    #[test]
    fn metrics_render_as_prometheus_text() {
        let m = Metrics::default();
        Metrics::incr(&m.reconcile_total, 3);
        Metrics::incr(&m.index_refused_total, 1);
        m.leader.store(true, Ordering::Relaxed);

        let text = m.render();
        assert!(text.contains("# TYPE wagon_operator_reconcile_total counter"));
        assert!(text.contains("\nwagon_operator_reconcile_total 3\n"));
        assert!(text.contains("\nwagon_operator_index_refused_total 1\n"));
        assert!(text.contains("# TYPE wagon_operator_leader gauge"));
        assert!(text.contains("\nwagon_operator_leader 1\n"));
        // Every line is either a comment or `name value`. A stray newline in
        // a HELP string would break a scrape, and HELP strings get edited.
        for line in text.lines() {
            assert!(
                line.starts_with('#') || line.split(' ').count() == 2,
                "not a valid exposition line: {line:?}"
            );
        }
    }

    #[test]
    fn readyz_is_not_ready_until_the_controller_starts() {
        let m = Metrics::default();
        assert_eq!(
            route("/readyz", &m).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        m.started.store(true, Ordering::Relaxed);
        assert_eq!(route("/readyz", &m).status(), StatusCode::OK);
    }

    /// A standby replica is healthy and ready. It just is not the one doing
    /// the work, and that difference belongs in the body and the gauge, not
    /// in the probe.
    #[test]
    fn a_standby_is_still_ready() {
        let m = Metrics::default();
        m.started.store(true, Ordering::Relaxed);
        assert!(!m.leader.load(Ordering::Relaxed));
        assert_eq!(route("/readyz", &m).status(), StatusCode::OK);
        assert_eq!(route("/healthz", &m).status(), StatusCode::OK);
    }

    #[test]
    fn an_unknown_path_is_a_404_not_a_200() {
        let m = Metrics::default();
        assert_eq!(route("/", &m).status(), StatusCode::NOT_FOUND);
        assert_eq!(route("/metrics/", &m).status(), StatusCode::NOT_FOUND);
    }

    /// End to end over a real socket, using the operator's own HTTP client.
    /// Both halves are ours, and a probe that works in a unit test but not
    /// over TCP is the failure mode worth ruling out.
    #[tokio::test]
    async fn the_listener_answers_over_tcp() {
        let metrics = Metrics::new();
        metrics.started.store(true, Ordering::Relaxed);
        Metrics::incr(&metrics.reconcile_total, 7);

        // `serve` binds the address itself, so the only way to find a free
        // port is to take one, let go of it, and hand over the number. That
        // leaves a window in which something else can take the port — and
        // this binary's TLS tests now open listeners of their own in
        // parallel, so the window is not theoretical. Lose the race, pick
        // another port.
        let (addr, tx) = {
            let mut attempt = 0;
            loop {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                drop(listener);

                let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                match serve(addr, metrics.clone(), async {
                    let _ = rx.await;
                })
                .await
                {
                    Ok(()) => break (addr, tx),
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 20 => {
                        attempt += 1;
                    }
                    Err(e) => panic!("binding the metrics listener: {e}"),
                }
            }
        };

        let node = Node {
            host: addr.ip().to_string(),
            port: addr.port() as i32,
            tls: None,
        };
        assert!(node.ready().await.unwrap(), "/readyz should be 200");

        let _ = tx.send(());
    }
}
