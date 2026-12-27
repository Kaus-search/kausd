//! `search_after`, `min_score` and `post_filter`: the parts of a search body
//! that decide which documents come back and are not the query.
//!
//! All three were read by nothing. A walk with `search_after` returned the
//! first page for ever and the other two returned documents the caller had
//! excluded, each with a 200 and a note in `wagon_notes` nobody looks at.
//!
//! Every case runs on the in-memory reference engine, on one shard and on
//! four, because a position that means one thing to a segment and another to a
//! merge is exactly the mistake there is to make.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, Engine, EngineOptions, MemEngine, TantivyEngine};

async fn call(app: &axum::Router, method: &str, uri: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

const DOCS: usize = 240;

/// Prices with every bit of an `f64` in use, so that a page boundary which
/// loses one in JSON shows up as a repeated or a missing document. Every
/// eighth document has no price at all.
fn doc(n: usize) -> Value {
    let bits = (n as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let colour = ["red", "blue", "green"][n % 3];
    let title = if n.is_multiple_of(5) {
        "shoe shoe shoe"
    } else {
        "a plain brown shoe in a box"
    };
    let mut doc = json!({ "id": format!("d{n:03}"), "colour": colour, "title": title });
    if !n.is_multiple_of(8) {
        doc["price"] = json!((bits >> 11) as f64 / (1u64 << 53) as f64 * 1000.0);
    }
    doc
}

/// The same documents behind each engine.
async fn engines() -> Vec<(&'static str, axum::Router, Option<tempfile::TempDir>)> {
    let mut out = Vec::new();
    for (name, shards) in [("mem", 1), ("one shard", 1), ("four shards", 4)] {
        let (engine, dir): (Arc<dyn Engine>, _) = if name == "mem" {
            (Arc::new(MemEngine::new()), None)
        } else {
            let dir = tempfile::tempdir().unwrap();
            let engine = TantivyEngine::open(EngineOptions {
                data_dir: dir.path().to_path_buf(),
                snapshot_interval: None,
                ..Default::default()
            })
            .expect("open");
            (Arc::new(engine), Some(dir))
        };
        let app = router(AppState::new(engine));
        let schema = json!({
            "shards": shards,
            "fields": [
                { "name": "id", "type": "keyword", "fast": true },
                { "name": "colour", "type": "keyword", "fast": true },
                { "name": "price", "type": "f64", "fast": true },
                { "name": "title", "type": "text" },
            ],
        });
        let (status, body) = call(&app, "PUT", "/v1/indices/shop", schema.to_string()).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        let lines: String = (0..DOCS)
            .map(|n| format!("{}\n", json!({ "op": "index", "doc": doc(n) })))
            .collect();
        let (_, body) = call(&app, "POST", "/v1/indices/shop/_bulk?refresh=true", lines).await;
        assert_eq!(body["errors"], false, "{name}: {body}");
        out.push((name, app, dir));
    }
    out
}

async fn es(app: &axum::Router, body: &Value) -> Value {
    let (status, out) = call(app, "POST", "/shop/_search", body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body} gave {out}");
    assert!(out.get("wagon_notes").is_none(), "{body} gave {out}");
    out
}

fn ids(out: &Value) -> Vec<String> {
    out["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn walking_with_search_after_sees_every_document_once_in_order() {
    let mut walks = Vec::new();
    for (name, app, _dir) in engines().await {
        for direction in ["asc", "desc"] {
            // `_id` is how a client written for Elasticsearch breaks ties.
            let sort = json!([{ "price": direction }, { "_id": "asc" }]);
            let whole = es(&app, &json!({ "size": DOCS, "sort": sort })).await;
            let whole = ids(&whole);
            assert_eq!(whole.len(), DOCS, "{name}");

            let mut walked = Vec::new();
            let mut body = json!({ "size": 7, "sort": sort });
            loop {
                let page = es(&app, &body).await;
                assert_eq!(
                    page["hits"]["total"]["value"], DOCS,
                    "{name}: the total is of the query, not of what is left"
                );
                let Some(last) = page["hits"]["hits"].as_array().unwrap().last() else {
                    break;
                };
                walked.extend(ids(&page));
                assert!(walked.len() <= DOCS, "{name}: the walk does not end");
                body["search_after"] = last["sort"].clone();
            }
            assert_eq!(walked, whole, "{name}, price {direction}");
            walks.push((direction, name, walked));
        }
    }
    // And the three engines agree on what the order is, including where the
    // documents with no price go.
    for direction in ["asc", "desc"] {
        let same: Vec<_> = walks.iter().filter(|w| w.0 == direction).collect();
        for other in &same[1..] {
            assert_eq!(same[0].2, other.2, "{direction}: {} disagrees", other.1);
        }
    }
}

#[tokio::test]
async fn relevance_order_can_be_walked_too() {
    for (name, app, _dir) in engines().await {
        let sort = json!([{ "_score": "desc" }, { "_id": "asc" }]);
        let query = json!({ "match": { "title": "brown shoe" } });
        let whole = es(&app, &json!({ "size": DOCS, "query": query, "sort": sort })).await;
        let first = es(&app, &json!({ "size": 50, "query": query, "sort": sort })).await;
        let after = first["hits"]["hits"][49]["sort"].clone();
        let rest = es(
            &app,
            &json!({ "size": DOCS, "query": query, "sort": sort, "search_after": after }),
        )
        .await;
        let mut both = ids(&first);
        both.extend(ids(&rest));
        assert_eq!(both, ids(&whole), "{name}");
    }
}

#[tokio::test]
async fn a_position_that_is_not_one_is_refused() {
    for (name, app, _dir) in engines().await {
        let sort = json!([{ "price": "asc" }, { "id": "asc" }]);
        for (body, says) in [
            (json!({ "search_after": [1.0] }), "needs a `sort`"),
            (
                json!({ "sort": sort, "search_after": [1.0] }),
                "one per key",
            ),
            (
                json!({ "sort": sort, "search_after": ["d001", 1.0] }),
                "`price` sorts on a number",
            ),
            (
                json!({ "sort": sort, "search_after": [1.0, 7] }),
                "`id` sorts on text",
            ),
            (
                json!({ "sort": sort, "search_after": [1.0, "d001"], "from": 5 }),
                "non-zero `from`",
            ),
        ] {
            let (status, out) = call(&app, "POST", "/shop/_search", body.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body} gave {out}");
            assert!(out.to_string().contains(says), "{name}: {body} gave {out}");
        }
    }
}

#[tokio::test]
async fn min_score_leaves_out_the_weak_matches_everywhere() {
    for (name, app, _dir) in engines().await {
        let query = json!({ "match": { "title": "brown shoe" } });
        let all = es(&app, &json!({ "size": DOCS, "query": query })).await;
        let scores: Vec<f64> = all["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_score"].as_f64().unwrap())
            .collect();
        let (best, worst) = (scores[0], scores[DOCS - 1]);
        assert!(best > worst, "{name}: every document scores the same");
        let floor = (best + worst) / 2.0;
        let strong = scores.iter().filter(|s| **s >= floor).count();

        // Sorting by a field turns scoring off, and the floor still has to
        // hold. The aggregation narrows with it, as Elasticsearch's does.
        for sort in [json!([{ "_score": "desc" }]), json!([{ "id": "asc" }])] {
            let out = es(
                &app,
                &json!({
                    "size": DOCS, "query": query, "sort": sort, "min_score": floor,
                    "aggs": { "n": { "value_count": { "field": "id" } } },
                }),
            )
            .await;
            assert_eq!(ids(&out).len(), strong, "{name}, sorted by {sort}");
            assert_eq!(out["hits"]["total"]["value"], strong, "{name}");
            assert_eq!(out["aggregations"]["n"]["value"], strong, "{name}");
        }

        // A count has no sort to score for either.
        let floored = json!({ "query": { "script_score": {
            "query": query, "script": { "source": "_score" }, "min_score": floor } } });
        let (status, out) = call(&app, "POST", "/shop/_count", floored.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{name}: {out}");
        assert_eq!(out["count"], strong, "{name}");

        // Nor do the best documents of a bucket change with the hits' order.
        let best = |sort: Value| {
            json!({ "size": 0, "query": query, "sort": sort,
                    "aggs": { "best": { "top_hits": { "size": 5 } } } })
        };
        let by_id = es(&app, &best(json!([{ "id": "asc" }]))).await;
        let by_score = es(&app, &best(json!([{ "_score": "desc" }]))).await;
        assert_eq!(by_id["aggregations"], by_score["aggregations"], "{name}");
    }
}

#[tokio::test]
async fn post_filter_narrows_the_hits_and_not_the_facets() {
    for (name, app, _dir) in engines().await {
        let out = es(
            &app,
            &json!({
                "size": DOCS,
                "post_filter": { "term": { "colour": "red" } },
                "aggs": { "colours": { "terms": { "field": "colour" } } },
            }),
        )
        .await;
        assert_eq!(out["hits"]["total"]["value"], DOCS / 3, "{name}");
        for hit in out["hits"]["hits"].as_array().unwrap() {
            assert_eq!(hit["_source"]["colour"], "red", "{name}");
        }
        let buckets = out["aggregations"]["colours"]["buckets"]
            .as_array()
            .unwrap();
        assert_eq!(buckets.len(), 3, "{name}: the other facets went away");
        for b in buckets {
            assert_eq!(b["doc_count"], DOCS / 3, "{name}");
        }

        // Without aggregations, and through the native route.
        let native = json!({
            "query": { "type": "match_all" }, "size": DOCS,
            "post_filter": { "type": "term", "field": "colour", "value": "blue" },
        });
        let (status, out) =
            call(&app, "POST", "/v1/indices/shop/_search", native.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{name}: {out}");
        assert_eq!(out["total"], DOCS / 3, "{name}");
    }
}
