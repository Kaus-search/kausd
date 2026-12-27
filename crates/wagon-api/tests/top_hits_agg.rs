//! `top_hits`: the best N documents in a bucket (issue #46).
//!
//! Every other aggregation reduces documents to a figure. This one keeps the
//! documents, which means it is the only one that has to answer the question
//! the collectors cannot: what is in the body. The collectors run where only
//! columns are in scope, so they render `_id` and `_score` and the engine
//! fills `_source` afterwards.
//!
//! That fill is what these tests are mostly about. The bug this codebase
//! keeps repeating is a read path that was missed -- the bounded document
//! store shipped having covered `doc_get` and not `doc_mget`, `fill_source`
//! or the highlighter, and search returned bodiless hits until a live server
//! showed it. So: nested two deep, and inside a `filters`, not just at the
//! top where it is easy.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, MemEngine};

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(
            body.map(|b| Body::from(b.to_string()))
                .unwrap_or(Body::empty()),
        )
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Six documents over two topics, with a number that differs per document.
async fn fixture() -> Router {
    let app = router(AppState::new(Arc::new(MemEngine::new())));
    let (s, v) = call(
        &app,
        "PUT",
        "/feed",
        Some(json!({"mappings": {"properties": {
            "id": {"type": "keyword"},
            "title": {"type": "text"},
            "topic": {"type": "keyword"},
            "likes": {"type": "long"}
        }}})),
    )
    .await;
    assert!(s.is_success(), "index creation failed: {v}");
    for i in 1..=6 {
        let topic = if i % 2 == 0 { "tech" } else { "food" };
        let (s, v) = call(
            &app,
            "PUT",
            &format!("/feed/_doc/{i}?refresh=true"),
            Some(json!({
                "id": i.to_string(),
                "title": format!("post number {i} about rust"),
                "topic": topic,
                "likes": i * 10
            })),
        )
        .await;
        assert!(s.is_success(), "write {i} failed: {v}");
    }
    app
}

async fn agg(app: &Router, body: Value) -> Value {
    let (status, v) = call(app, "POST", "/feed/_search", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["aggregations"].clone()
}

#[tokio::test]
async fn the_best_documents_in_each_bucket_come_back_with_their_bodies() {
    let app = fixture().await;
    let a = agg(
        &app,
        json!({"size": 0, "aggs": {"by_topic": {
            "terms": {"field": "topic"},
            "aggs": {"best": {"top_hits": {"size": 2}}}}}}),
    )
    .await;
    let buckets = a["by_topic"]["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 2, "two topics: {a}");
    for b in buckets {
        let hits = b["best"]["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2, "size: 2 per bucket");
        // The bucket's own count, not the number returned. Three documents
        // carry each topic and `size` cut it to two; reporting two would
        // make the aggregation useless for "how many, and show me some".
        assert_eq!(b["best"]["hits"]["total"]["value"], 3);
        for h in hits {
            assert!(h.get("_id").is_some(), "a hit with no id: {h}");
            let src = h
                .get("_source")
                .unwrap_or_else(|| panic!("a bodiless hit: {h}"));
            assert_eq!(
                src["topic"], b["key"],
                "a document landed in the wrong bucket"
            );
        }
    }
}

/// The nesting the issue asked to be tested before this is believed.
#[tokio::test]
async fn a_top_hits_inside_a_filters_inside_a_terms_still_gets_its_bodies() {
    let app = fixture().await;
    let a = agg(
        &app,
        json!({"size": 0, "aggs": {"by_topic": {
            "terms": {"field": "topic"},
            "aggs": {"popular": {
                "filters": {"filters": {"all": {"match_all": {}}}},
                "aggs": {"best": {"top_hits": {"size": 1}}}}}}}}),
    )
    .await;
    let buckets = a["by_topic"]["buckets"].as_array().unwrap();
    assert!(!buckets.is_empty(), "no buckets: {a}");
    let mut seen = 0;
    for b in buckets {
        let hits = b["popular"]["buckets"]["all"]["best"]["hits"]["hits"]
            .as_array()
            .unwrap_or_else(|| panic!("no nested hits in {b}"));
        for h in hits {
            assert!(
                h.get("_source").is_some(),
                "two levels down and the body is missing: {h}"
            );
            seen += 1;
        }
    }
    assert!(seen > 0, "the nested top_hits returned nothing at all");
}

#[tokio::test]
async fn the_default_size_is_three() {
    let app = fixture().await;
    let a = agg(&app, json!({"size": 0, "aggs": {"t": {"top_hits": {}}}})).await;
    assert_eq!(a["t"]["hits"]["hits"].as_array().unwrap().len(), 3);
    assert_eq!(
        a["t"]["hits"]["total"]["value"], 6,
        "total is the match count"
    );
}

/// Refused, not noted. An unknown key elsewhere in an aggregation body is
/// reported through `wagon_notes` and ignored; these two choose which
/// documents come back, so accepting and ignoring them answers a different
/// question than the one asked.
#[tokio::test]
async fn an_explicit_sort_is_refused_rather_than_ignored() {
    let app = fixture().await;
    for key in ["sort", "from"] {
        let body = json!({"size": 0, "aggs": {"t": {"top_hits": {
            "size": 1, key: if key == "sort" { json!([{"likes": {"order": "desc"}}]) } else { json!(1) }}}}});
        let (status, v) = call(&app, "POST", "/feed/_search", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "`{key}` was accepted: {v}");
        let reason = v["error"]["reason"].as_str().unwrap_or("");
        assert!(
            reason.contains(key),
            "the error does not name `{key}`: {reason}"
        );
    }
}

#[tokio::test]
async fn a_size_that_is_not_a_number_is_refused() {
    let app = fixture().await;
    let (status, v) = call(
        &app,
        "POST",
        "/feed/_search",
        Some(json!({"size": 0, "aggs": {"t": {"top_hits": {"size": "three"}}}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
}

/// A `top_hits` costs `size` documents per enclosing bucket, so the limiter
/// counts it by `size` rather than as one metric. Without that, a small
/// `top_hits` under a large `terms` slips under a limit meant to stop it.
#[tokio::test]
async fn a_huge_top_hits_is_stopped_by_the_cost_limiter() {
    let app = fixture().await;
    let (status, v) = call(
        &app,
        "POST",
        "/feed/_search",
        Some(json!({"size": 0, "aggs": {"t": {"top_hits": {"size": 100_000}}}})),
    )
    .await;
    assert_ne!(
        status,
        StatusCode::OK,
        "a top_hits of 100,000 was allowed through: {v}"
    );
}

#[tokio::test]
async fn an_empty_result_gives_an_empty_bucket_rather_than_an_error() {
    let app = fixture().await;
    let a = agg(
        &app,
        json!({"size": 0,
               "query": {"match": {"title": "nothingmatchesthis"}},
               "aggs": {"t": {"top_hits": {"size": 2}}}}),
    )
    .await;
    assert_eq!(a["t"]["hits"]["hits"].as_array().unwrap().len(), 0);
    assert_eq!(a["t"]["hits"]["total"]["value"], 0);
    assert_eq!(a["t"]["hits"]["max_score"], Value::Null);
}
