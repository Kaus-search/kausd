//! Tracing spans and Prometheus metrics for the request path.

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tracing::Instrument;

static HANDLE: OnceLock<Option<PrometheusHandle>> = OnceLock::new();

/// Install the Prometheus recorder, once per process, and hand back the handle
/// `/metrics` renders from. Returns `None` if another recorder got there first,
/// which is what happens when tests build several routers.
pub fn install() -> Option<PrometheusHandle> {
    HANDLE
        .get_or_init(|| {
            PrometheusBuilder::new()
                .set_buckets_for_metric(
                    Matcher::Full("wagon_http_request_duration_seconds".to_string()),
                    &[
                        0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
                        5.0,
                    ],
                )
                .ok()?
                .install_recorder()
                .ok()
        })
        .clone()
}

/// Per-request span plus request count and latency histogram, labelled by the
/// matched route rather than the concrete path so cardinality stays bounded.
pub async fn track(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".to_string());

    let span = tracing::info_span!(
        "http_request",
        http.method = %method,
        http.route = %route,
        http.status = tracing::field::Empty,
        latency_ms = tracing::field::Empty,
    );

    let started = Instant::now();
    let response = next.run(req).instrument(span.clone()).await;
    let elapsed = started.elapsed();
    let status = response.status().as_u16();

    span.record("http.status", status);
    span.record("latency_ms", elapsed.as_millis() as u64);

    metrics::counter!(
        "wagon_http_requests_total",
        "method" => method.to_string(),
        "route" => route.clone(),
        "status" => status.to_string(),
    )
    .increment(1);
    metrics::histogram!(
        "wagon_http_request_duration_seconds",
        "method" => method.to_string(),
        "route" => route,
    )
    .record(elapsed.as_secs_f64());

    response
}

/// Counters for the write and search paths, recorded by the handlers.
pub fn record_write(index: &str, op: &'static str) {
    metrics::counter!("wagon_writes_total", "index" => index.to_string(), "op" => op).increment(1);
}

/// `took` is this node's wall clock for the whole search, and a [`Duration`]
/// rather than the response's `took_ms`: a whole number of milliseconds is zero
/// for most searches against a warm index, so the summary read as no time at all.
pub fn record_search(index: &str, took: Duration, timed_out: bool) {
    metrics::counter!("wagon_searches_total", "index" => index.to_string()).increment(1);
    metrics::histogram!("wagon_search_duration_seconds", "index" => index.to_string())
        .record(took.as_secs_f64());
    if timed_out {
        metrics::counter!("wagon_search_timeouts_total", "index" => index.to_string()).increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_faster_than_a_millisecond_is_not_recorded_as_zero() {
        let handle = install().expect("nothing else in this binary installs a recorder");
        record_search("fast", Duration::from_micros(250), false);
        record_search("fast", Duration::from_micros(250), false);

        let text = handle.render();
        let sum: f64 = text
            .lines()
            .find_map(|l| l.strip_prefix("wagon_search_duration_seconds_sum{index=\"fast\"} "))
            .expect("the summary is rendered")
            .parse()
            .unwrap();
        assert!((sum - 0.0005).abs() < 1e-9, "two 250us searches: {sum}");
    }
}
