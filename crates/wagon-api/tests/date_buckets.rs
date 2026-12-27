//! `date_histogram` over calendar units and offsets, aggregations inside its
//! buckets and those of `range`, and `percentile_ranks`,
//! on the in-memory reference engine, on one shard and on four.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, Engine, EngineOptions, MemEngine, TantivyEngine};
use wagon_core::date::parse_iso_millis;

async fn call(app: &axum::Router, method: &str, uri: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

const INSTANTS: [&str; 6] = [
    "2023-12-31T23:59:59",
    "2024-01-01T00:00:00",
    // Already 1 February in India.
    "2024-01-31T19:00:00",
    "2024-02-29T12:00:00",
    "2024-05-01T00:00:00",
    "2024-05-31T00:00:00",
];

async fn engines() -> Vec<(&'static str, axum::Router, tempfile::TempDir)> {
    let mut out = Vec::new();
    for (name, shards) in [("mem", 1), ("one shard", 1), ("four shards", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let engine: Arc<dyn Engine> = if name == "mem" {
            Arc::new(MemEngine::new())
        } else {
            let opts = EngineOptions {
                data_dir: dir.path().to_path_buf(),
                snapshot_interval: None,
                ..Default::default()
            };
            Arc::new(TantivyEngine::open(opts).expect("open"))
        };
        let app = router(AppState::new(engine));
        let schema = json!({"shards": shards, "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "at", "type": "date", "fast": true},
            {"name": "ms", "type": "i64", "fast": true},
            {"name": "many", "type": "i64", "fast": true, "multi": true},
            {"name": "tags", "type": "keyword", "fast": true, "multi": true},
        ]});
        let (status, body) = call(&app, "PUT", "/v1/indices/log", schema.to_string()).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        let lines: String = (0..100)
            .map(|n| {
                let at = parse_iso_millis(INSTANTS[n % 6]).unwrap();
                let doc = json!({
                    "id": format!("d{n}"), "at": at, "ms": n + 1,
                    // Back in the first bucket after leaving it.
                    "many": [1, 20, 2], "tags": ["a", "b", "a"],
                });
                format!("{}\n", json!({"op": "index", "doc": doc}))
            })
            .collect();
        let (_, body) = call(&app, "POST", "/v1/indices/log/_bulk?refresh=true", lines).await;
        assert_eq!(body["errors"], false, "{name}: {body}");
        out.push((name, app, dir));
    }
    out
}

async fn agg(app: &axum::Router, agg: Value) -> (StatusCode, Value) {
    let body = json!({"size": 0, "aggs": {"a": agg}});
    let (status, out) = call(app, "POST", "/log/_search", body.to_string()).await;
    assert!(out.get("wagon_notes").is_none(), "{body} gave {out}");
    (status, out["aggregations"]["a"].clone())
}

#[tokio::test]
async fn months_and_quarters_are_cut_where_the_calendar_cuts_them() {
    // 100 documents over six instants: the first four have 17, the rest 16.
    let cases = [
        (
            json!({"calendar_interval": "month"}),
            vec![
                ("2023-12-01", 17),
                ("2024-01-01", 34),
                ("2024-02-01", 17),
                ("2024-03-01", 0),
                ("2024-04-01", 0),
                ("2024-05-01", 32),
            ],
        ),
        (
            json!({"calendar_interval": "1q", "min_doc_count": 1}),
            vec![("2023-10-01", 17), ("2024-01-01", 51), ("2024-04-01", 32)],
        ),
        (
            json!({"calendar_interval": "1M", "time_zone": "+05:30"}),
            vec![
                // The instant one second before the new year in UTC is
                // already in January there.
                ("2023-12-31T18:30", 34),
                ("2024-01-31T18:30", 34),
                ("2024-02-29T18:30", 0),
                ("2024-03-31T18:30", 0),
                ("2024-04-30T18:30", 32),
            ],
        ),
        (
            json!({"fixed_interval": "1d", "time_zone": "+05:30", "min_doc_count": 1}),
            vec![
                ("2023-12-31T18:30", 34),
                ("2024-01-31T18:30", 17),
                ("2024-02-28T18:30", 17),
                ("2024-04-30T18:30", 16),
                ("2024-05-30T18:30", 16),
            ],
        ),
    ];
    for (name, app, _dir) in engines().await {
        for (how, want) in &cases {
            let mut body = how.clone();
            body["field"] = json!("at");
            let (status, got) = agg(&app, json!({"date_histogram": body})).await;
            assert_eq!(status, StatusCode::OK, "{name}: {how}");
            let got: Vec<(i64, u64)> = got["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| (b["key"].as_i64().unwrap(), b["doc_count"].as_u64().unwrap()))
                .collect();
            let want: Vec<(i64, u64)> = want
                .iter()
                .map(|(at, n)| (parse_iso_millis(at).unwrap(), *n))
                .collect();
            assert_eq!(got, want, "{name}: {how}");
        }
    }
}

#[tokio::test]
async fn a_percentile_rank_is_the_inverse_of_a_percentile() {
    for (name, app, _dir) in engines().await {
        let ranks = json!({"percentile_ranks": {"field": "ms", "values": [0, 25, 90, 1000]}});
        let (_, got) = agg(&app, ranks).await;
        let want = json!({"0.0": 0.0, "25.0": 25.0, "90.0": 90.0, "1000.0": 100.0});
        assert_eq!(got["values"], want, "{name}");

        // Two keys and not one: both used to be written as `100.0`.
        let close = json!({"percentiles": {"field": "ms", "percents": [99.99, 100]}});
        let (_, got) = agg(&app, close).await;
        assert_eq!(got["values"].as_object().unwrap().len(), 2, "{name}: {got}");
    }
}

#[tokio::test]
async fn date_and_range_buckets_hold_aggregations_of_their_own() {
    let sub = json!({
        "total": {"sum": {"field": "ms"}},
        "mean": {"avg": {"field": "ms"}},
        "best": {"top_hits": {"size": 1}},
        "low": {"range": {"field": "ms", "ranges": [{"to": 11}]}, "aggs": {
            "months": {"date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": {
                "top": {"max": {"field": "ms"}}}}}},
    });
    for (name, app, _dir) in engines().await {
        let months = json!({
            "date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": sub,
        });
        let (status, got) = agg(&app, months).await;
        assert_eq!(status, StatusCode::OK, "{name}: {got}");
        // Document n holds n + 1 and the instant n % 6, so December is
        // 1, 7, .. 97, and March has nothing.
        let december = &got["buckets"][0];
        assert_eq!(december["doc_count"], 17, "{name}");
        assert_eq!(december["total"]["value"], 833.0, "{name}: {december}");
        assert_eq!(december["mean"]["value"], 49.0, "{name}");
        assert_eq!(december["best"]["hits"]["total"]["value"], 17, "{name}");
        let id = &december["best"]["hits"]["hits"][0];
        assert_eq!(id["_source"]["id"], id["_id"], "{name}: a hit has its body");
        let low = &december["low"]["buckets"][0];
        assert_eq!(low["doc_count"], 2, "{name}: {low}");
        assert_eq!(low["months"]["buckets"][0]["top"]["value"], 7.0, "{name}");

        let march = &got["buckets"][3];
        assert_eq!(march["doc_count"], 0, "{name}");
        assert_eq!(march["total"]["value"], 0.0, "{name}: {march}");
        assert_eq!(march["mean"]["value"], Value::Null, "{name}");
        assert_eq!(march["best"]["hits"]["hits"], json!([]), "{name}");
        assert_eq!(march["low"]["buckets"][0]["doc_count"], 0, "{name}");
        assert_eq!(got["buckets"].as_array().unwrap().len(), 6, "{name}");

        let halves = json!({
            "range": {"field": "ms", "ranges": [{"to": 51}, {"from": 51}, {"from": 500}]},
            "aggs": {"total": {"sum": {"field": "ms"}}, "mean": {"avg": {"field": "ms"}}},
        });
        let (status, got) = agg(&app, halves).await;
        assert_eq!(status, StatusCode::OK, "{name}: {got}");
        let got: Vec<_> = got["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                json!([
                    b["key"],
                    b["doc_count"],
                    b["total"]["value"],
                    b["mean"]["value"]
                ])
            })
            .collect();
        let want = [
            json!(["*-51.0", 50, 1275.0, 25.5]),
            json!(["51.0-*", 50, 3775.0, 75.5]),
            json!(["500.0-*", 0, 0.0, null]),
        ];
        assert_eq!(got, want, "{name}");
    }
}

/// Every document here holds two values of one bucket with one of another in
/// between, and is in each bucket once. The empty query and the filtered one
/// take different paths through the collector.
#[tokio::test]
async fn a_document_counts_once_in_a_bucket_it_has_several_values_in() {
    let kinds = [
        json!({"range": {"field": "many", "ranges": [{"to": 10}, {"from": 10}]}}),
        json!({"histogram": {"field": "many", "interval": 10, "min_doc_count": 1}}),
        json!({"terms": {"field": "tags"}}),
    ];
    for (name, app, _dir) in engines().await {
        for kind in &kinds {
            for query in [
                json!({"match_all": {}}),
                json!({"range": {"ms": {"gte": 1}}}),
            ] {
                for aggs in [json!({}), json!({"n": {"value_count": {"field": "ms"}}})] {
                    let mut a = kind.clone();
                    a["aggs"] = aggs.clone();
                    let body = json!({"size": 0, "query": query, "aggs": {"a": a}});
                    let (status, got) = call(&app, "POST", "/log/_search", body.to_string()).await;
                    assert_eq!(status, StatusCode::OK, "{name}: {body}: {got}");
                    let buckets = got["aggregations"]["a"]["buckets"].as_array().unwrap();
                    assert_eq!(buckets.len(), 2, "{name}: {body}: {got}");
                    for b in buckets {
                        assert_eq!(b["doc_count"], 100, "{name}: {body}: {got}");
                        if aggs.get("n").is_some() {
                            assert_eq!(b["n"]["value"], 100, "{name}: {body}: {got}");
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn an_aggregation_that_cannot_hold_another_says_so() {
    for (name, app, _dir) in engines().await {
        let inner = json!({"n": {"value_count": {"field": "ms"}}});
        for kind in ["value_count", "stats", "avg", "cardinality"] {
            let (status, _) = agg(&app, json!({kind: {"field": "ms"}, "aggs": inner})).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {kind}");
        }
    }
    let (_, app, _dir) = engines().await.remove(1);
    let filter = json!({"f": {"filter": {"match_all": {}}}});
    for outer in [
        json!({"range": {"field": "ms", "ranges": [{"to": 5}]}, "aggs": filter}),
        json!({"date_histogram": {"field": "at", "fixed_interval": "1d"}, "aggs": filter}),
    ] {
        let (status, _) = agg(&app, outer.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{outer}");
    }
}
