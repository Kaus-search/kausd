//! Requests that are almost right. Each of these once stopped the server,
//! blocked it for everyone else, or was answered wrongly without a word;
//! `scripts/malformed.py` is what found them, and looks for more.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, EngineOptions, TantivyEngine};

async fn call(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let opts = EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    };
    let engine = Arc::new(TantivyEngine::open(opts).expect("open"));
    (router(AppState::new(engine)), dir)
}

/// An index of these documents, whose ids count from zero.
async fn index(app: &axum::Router, docs: &[Value]) {
    let mappings = json!({"mappings": {"properties": {
        "at": {"type": "date"}, "n": {"type": "long"}}}});
    let (status, body) = call(app, "PUT", "/t", mappings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (i, doc) in docs.iter().enumerate() {
        let uri = format!("/t/_doc/{i}?refresh=true");
        let (status, body) = call(app, "PUT", &uri, doc.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

fn ids(body: &Value) -> Vec<&str> {
    let hits = body["hits"]["hits"].as_array().expect("hits");
    hits.iter().map(|h| h["_id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_template_of_the_wrong_shape_is_refused_and_blocks_nothing() {
    let (app, _dir) = app();
    for part in ["settings", "mappings", "aliases"] {
        for wrong in [json!([]), json!("x"), json!(1)] {
            let template = json!({"index_patterns": ["a*"], "template": {part: wrong}});
            let (status, body) = call(&app, "PUT", "/_index_template/a", template.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{template}: {body}");
            let (status, body) = call(&app, "PUT", "/_component_template/c", template).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{part}: {body}");
        }
    }
    let (status, body) = call(
        &app,
        "PUT",
        "/abc",
        json!({"mappings": {"properties": {"n": {"type": "long"}}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn an_index_of_too_many_shards_is_refused() {
    let (app, _dir) = app();
    let settings = json!({"settings": {"number_of_shards": 2_000_000_000},
        "mappings": {"properties": {"n": {"type": "long"}}}});
    let (status, body) = call(&app, "PUT", "/t", settings).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("1024"), "{body}");
}

#[tokio::test]
async fn a_date_past_the_reach_of_the_index_stays_at_its_end() {
    let (app, _dir) = app();
    index(
        &app,
        &[
            json!({"at": "9999-12-31"}),
            json!({"at": "2024-05-01"}),
            json!({"at": "0001-01-01"}),
            json!({"at": "1999-05-01"}),
        ],
    )
    .await;
    let by_date = json!({"sort": [{"at": "asc"}]});
    let (_, body) = call(&app, "POST", "/t/_search", by_date).await;
    assert_eq!(ids(&body), ["2", "3", "1", "0"], "{body}");
    let range = |r: Value| json!({"query": {"range": {"at": r}}, "sort": [{"at": "asc"}]});
    for (bounds, expected) in [
        (json!({"gte": "2000-01-01"}), vec!["1", "0"]),
        (json!({"lt": "2000-01-01"}), vec!["2", "3"]),
        (
            json!({"gte": "1000-01-01", "lte": "9999-12-31"}),
            vec!["2", "3", "1", "0"],
        ),
        (json!({"gte": "now+1000y"}), vec!["0"]),
    ] {
        let (_, body) = call(&app, "POST", "/t/_search", range(bounds.clone())).await;
        assert_eq!(ids(&body), expected, "{bounds}: {body}");
    }
}

#[tokio::test]
async fn a_date_too_far_away_to_be_one_is_refused() {
    let (app, _dir) = app();
    index(&app, &[json!({"at": "2024-05-01"})]).await;
    for at in [
        "now-9000000000000000000y",
        "now+9000000000000000000M",
        "now+200000y+200000y",
        "999999999999999-01-01",
        "9223372036854775807||/d",
    ] {
        let query = json!({"query": {"range": {"at": {"gte": at}}}});
        let (status, body) = call(&app, "POST", "/t/_search", query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{at}: {body}");
    }
}

#[tokio::test]
async fn every_document_has_an_id() {
    let (app, _dir) = app();
    index(&app, &[json!({"n": 1}), json!({})]).await;
    let query = json!({"query": {"exists": {"field": "_id"}}});
    let (status, body) = call(&app, "POST", "/t/_search", query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["total"]["value"], 2, "{body}");
}

#[tokio::test]
async fn a_histogram_wider_than_its_numbers_is_answered() {
    let (app, _dir) = app();
    index(
        &app,
        &[json!({"n": 1}), json!({"n": i64::MAX}), json!({"n": -1})],
    )
    .await;
    let query = json!({"size": 0, "aggs": {"a": {"histogram": {
        "field": "n", "interval": 1_i64 << 62, "min_doc_count": 0}}}});
    let (status, body) = call(&app, "POST", "/t/_search", query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let buckets = body["aggregations"]["a"]["buckets"].as_array().unwrap();
    let counts: Vec<_> = buckets.iter().map(|b| b["doc_count"].as_u64()).collect();
    assert_eq!(counts, [Some(1), Some(1), Some(1)], "{body}");
}

/// Not malformed at all, but no debug build could answer these: a clause was
/// asked about a document that comes before its first match.
#[tokio::test]
async fn a_clause_that_starts_after_the_document_is_no_failure() {
    let (app, _dir) = app();
    index(&app, &[]).await;
    // Every one holds the words of the phrases, and only every other one holds
    // the phrases.
    for i in 0..20 {
        let t = ["fox big quick", "quick big red fox"][i % 2];
        let (status, body) = call(&app, "PUT", &format!("/t/_doc/{i}"), json!({"t": t})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = call(&app, "POST", "/t/_refresh", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let words = |text: &str| json!({"type": "match", "field": "t", "text": text});
    let late = [
        json!({"type": "phrase", "field": "t", "text": "quick big"}),
        json!({"type": "phrase", "field": "t", "text": "quick red", "slop": 1}),
        json!({"type": "phrase_prefix", "field": "t", "text": "quick bi"}),
        json!({"type": "bool", "must": [words("quick"), words("red")]}),
    ];
    for clause in late {
        let not = json!({"query": {"type": "bool", "must_not": [clause.clone()]}});
        let (status, body) = call(&app, "POST", "/v1/indices/t/_search", not).await;
        assert_eq!(status, StatusCode::OK, "{clause}: {body}");
        assert_eq!(body["total"], 10, "{clause}: {body}");

        let either = json!({"type": "bool", "should": [words("fox"), clause]});
        for (query, matched) in [(either, true), (clause, false)] {
            let asked = json!({"id": "0", "query": query});
            let (status, body) = call(&app, "POST", "/v1/indices/t/_explain", asked).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            assert_eq!(body["matched"], matched, "{query}: {body}");
        }
    }
}
