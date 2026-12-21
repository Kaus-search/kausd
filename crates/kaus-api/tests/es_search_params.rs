//! Search parameters that were accepted on the URL and ignored.
//!
//! Elasticsearch takes `q`, `size`, `from` and `sort` on the query string as
//! well as in the body. Kaus read three query-string keys -- `routing`,
//! `scroll`, `search_type` -- and silently dropped the rest, so each of
//! these came back with HTTP 200 and the wrong documents:
//!
//! * `?q=title:alpha` returned **every document in the index**. A caller
//!   filtering with a URI search got the whole corpus and nothing to say the
//!   filter had not been applied.
//! * `?size=100` returned ten, the default.
//! * `?from=` never paged, so every page was page one.
//! * `?sort=` left the order to scoring.
//!
//! The body already had a guard against exactly this -- `unknown_search_keys`
//! reports a top-level key Kaus does not read, because "`{"quary": ...}` is a
//! typo that turns a filtered search into a match_all over the whole index".
//! The query string had no such guard, so the same mistake one layer out was
//! invisible. It is reported now too, which is what the last test pins.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use kaus_api::{router, AppState, MemEngine};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

fn app() -> Router {
    router(AppState::new(Arc::new(MemEngine::new())))
}

async fn json_call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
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
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, json)
}

/// Twelve documents, so that a `size` that is ignored shows up as the
/// default ten rather than as "everything", which is the same number when
/// the corpus is small enough.
async fn seeded() -> Router {
    let app = app();
    let (st, _) = json_call(
        &app,
        "PUT",
        "/v1/indices/t",
        json!({"fields": [
            {"name": "id", "type": "keyword"},
            {"name": "title", "type": "text"},
            {"name": "n", "type": "i64", "fast": true}
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "index create");
    for i in 1..=12 {
        let (st, body) = json_call(
            &app,
            "PUT",
            &format!("/t/_doc/{i}?refresh=true"),
            json!({"title": format!("doc{i}"), "n": i}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "seed {i}: {body}");
    }
    app
}

fn ids(body: &Value) -> Vec<String> {
    body["hits"]["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .map(|h| h["_id"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_uri_search_is_refused_rather_than_answered_with_everything() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/t/_search?q=title:doc1", json!({})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "`?q=` was ignored, so a filtered search returned the whole index: {body}"
    );
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("query"),
        "the refusal should say where to put the query instead: {body}"
    );
}

#[tokio::test]
async fn size_on_the_url_is_honoured() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?size=3", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body).len(),
        3,
        "?size=3 did not limit the page: {body}"
    );
}

#[tokio::test]
async fn size_zero_on_the_url_returns_no_hits() {
    // The aggregation-only search, which is how most dashboards ask.
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?size=0", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(ids(&body).is_empty(), "?size=0 still returned hits: {body}");
    assert_eq!(body["hits"]["total"]["value"], json!(12), "{body}");
}

#[tokio::test]
async fn from_on_the_url_pages() {
    let app = seeded().await;
    let (_, first) = json_call(&app, "POST", "/t/_search?size=3&sort=n:asc", json!({})).await;
    let (_, second) = json_call(
        &app,
        "POST",
        "/t/_search?size=3&from=3&sort=n:asc",
        json!({}),
    )
    .await;
    assert_eq!(ids(&first), vec!["1", "2", "3"], "{first}");
    assert_eq!(
        ids(&second),
        vec!["4", "5", "6"],
        "?from= did not move the page: {second}"
    );
}

#[tokio::test]
async fn sort_on_the_url_orders_the_hits() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?sort=n:desc&size=3", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec!["12", "11", "10"], "{body}");
}

#[tokio::test]
async fn a_bare_field_in_sort_is_ascending_as_elasticsearch_reads_it() {
    let app = seeded().await;
    let (_, body) = json_call(&app, "POST", "/t/_search?sort=n&size=2", json!({})).await;
    assert_eq!(ids(&body), vec!["1", "2"], "{body}");
}

#[tokio::test]
async fn the_body_wins_where_it_sets_the_same_thing() {
    let app = seeded().await;
    let (_, body) = json_call(&app, "POST", "/t/_search?size=9", json!({"size": 2})).await;
    assert_eq!(
        ids(&body).len(),
        2,
        "the body is the more specific of the two: {body}"
    );
}

#[tokio::test]
async fn a_size_that_is_not_a_number_is_refused() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?size=lots", json!({})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn a_sort_direction_that_is_not_a_direction_is_refused() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?sort=n:sideways", json!({})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
}

/// The systemic half: the next parameter nobody wires up says so by itself.
#[tokio::test]
async fn a_query_string_parameter_the_server_does_not_read_is_reported() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_search?sixe=3", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let notes = body["kaus_notes"].as_array().cloned().unwrap_or_default();
    assert!(
        notes.iter().any(|n| n["key"] == json!("?sixe")),
        "a misspelt `size` silently returned the default page: {body}"
    );
}

#[tokio::test]
async fn the_parameters_the_server_does_read_are_not_reported() {
    let app = seeded().await;
    let (_, body) = json_call(
        &app,
        "POST",
        "/t/_search?size=2&from=1&sort=n:asc&track_total_hits=true&pretty=true",
        json!({}),
    )
    .await;
    assert!(
        body.get("kaus_notes").is_none(),
        "ordinary parameters should not be reported as ignored: {body}"
    );
}
