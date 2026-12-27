//! `_source` filtering, in all four spellings Elasticsearch accepts.
//!
//! Until 1.6.5 `excludes` was parsed and thrown away, and the query-string
//! forms were not read at all. A caller that asked for a field to be left out
//! was handed it, with HTTP 200 and nothing in the response to say the
//! instruction had been dropped -- which is the worst way for this particular
//! thing to fail, because people exclude fields they do not want to see.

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

/// One index, one document with something in it worth not returning.
async fn fixture() -> Router {
    let app = router(AppState::new(Arc::new(MemEngine::new())));
    let (s, _) = call(
        &app,
        "PUT",
        "/s",
        Some(json!({"mappings": {"properties": {
            "id": {"type": "keyword"},
            "public": {"type": "text"},
            "secret": {"type": "text"}
        }}})),
    )
    .await;
    assert!(s.is_success(), "index creation failed");
    let (s, _) = call(
        &app,
        "PUT",
        "/s/_doc/1?refresh=true",
        Some(json!({"id": "1", "public": "ok", "secret": "PRIVATE"})),
    )
    .await;
    assert!(s.is_success(), "write failed");
    app
}

async fn hit_source(app: &Router, uri: &str, body: Value) -> Value {
    let (status, v) = call(app, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["hits"]["hits"][0]["_source"].clone()
}

fn keys(v: &Value) -> Vec<String> {
    v.as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn excludes_in_the_body_removes_the_field() {
    let app = fixture().await;
    let src = hit_source(
        &app,
        "/s/_search",
        json!({"query": {"match_all": {}}, "_source": {"excludes": ["secret"]}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["id", "public"], "{src}");
}

#[tokio::test]
async fn excludes_wins_over_includes_in_the_body() {
    let app = fixture().await;
    let src = hit_source(
        &app,
        "/s/_search",
        json!({"query": {"match_all": {}},
               "_source": {"includes": ["public", "secret"], "excludes": ["secret"]}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["public"], "{src}");
}

#[tokio::test]
async fn the_query_string_forms_are_read_on_a_search() {
    let app = fixture().await;

    let src = hit_source(
        &app,
        "/s/_search?_source_excludes=secret",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["id", "public"], "{src}");

    let src = hit_source(
        &app,
        "/s/_search?_source_includes=public",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["public"], "{src}");

    // Comma-separated, as Elasticsearch spells a list on the URL.
    let src = hit_source(
        &app,
        "/s/_search?_source_excludes=secret,id",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["public"], "{src}");
}

#[tokio::test]
async fn the_query_string_forms_are_read_on_a_get() {
    let app = fixture().await;

    let (status, v) = call(&app, "GET", "/s/_doc/1?_source_excludes=secret", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(keys(&v["_source"]), vec!["id", "public"], "{v}");

    let (_, v) = call(&app, "GET", "/s/_doc/1?_source_includes=public", None).await;
    assert_eq!(keys(&v["_source"]), vec!["public"], "{v}");
}

#[tokio::test]
async fn a_get_without_the_parameters_is_unchanged() {
    let app = fixture().await;
    let (status, v) = call(&app, "GET", "/s/_doc/1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(keys(&v["_source"]), vec!["id", "public", "secret"], "{v}");
    assert_eq!(v["found"], true);
}

#[tokio::test]
async fn a_missing_document_answers_exactly_as_it_did_before() {
    // The filtering runs on the way out, so it must leave the branch where
    // there is nothing to filter completely alone. Asserted by comparing the
    // two answers rather than by pinning a shape: what matters here is that
    // the parameters changed nothing, not what a 404 happens to look like.
    let app = fixture().await;
    let (plain_status, plain) = call(&app, "GET", "/s/_doc/nope", None).await;
    let (filtered_status, filtered) =
        call(&app, "GET", "/s/_doc/nope?_source_excludes=secret", None).await;

    assert_eq!(plain_status, StatusCode::NOT_FOUND);
    assert_eq!(filtered_status, plain_status);
    assert_eq!(filtered, plain, "the parameters changed a not-found answer");
}

#[tokio::test]
async fn excluding_a_field_that_is_not_there_changes_nothing() {
    let app = fixture().await;
    let src = hit_source(
        &app,
        "/s/_search?_source_excludes=nosuchfield",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(keys(&src), vec!["id", "public", "secret"], "{src}");
}

#[tokio::test]
async fn the_spellings_that_already_worked_still_work() {
    let app = fixture().await;

    for (body, want) in [
        (
            json!({"query": {"match_all": {}}}),
            vec!["id", "public", "secret"],
        ),
        (
            json!({"query": {"match_all": {}}, "_source": true}),
            vec!["id", "public", "secret"],
        ),
        (
            json!({"query": {"match_all": {}}, "_source": ["public"]}),
            vec!["public"],
        ),
        (
            json!({"query": {"match_all": {}}, "_source": "public"}),
            vec!["public"],
        ),
        (
            json!({"query": {"match_all": {}}, "_source": {"includes": ["public"]}}),
            vec!["public"],
        ),
    ] {
        let src = hit_source(&app, "/s/_search", body.clone()).await;
        assert_eq!(keys(&src), want, "{body} gave {src}");
    }

    // `false` asks for no source at all.
    let src = hit_source(
        &app,
        "/s/_search",
        json!({"query": {"match_all": {}}, "_source": false}),
    )
    .await;
    assert!(keys(&src).is_empty(), "{src}");
}
