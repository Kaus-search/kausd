//! Search parameters that were accepted on the URL and ignored.
//!
//! Elasticsearch takes `q`, `size`, `from` and `sort` on the query string as
//! well as in the body. Wagon read three query-string keys -- `routing`,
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
//! reports a top-level key Wagon does not read, because "`{"quary": ...}` is a
//! typo that turns a filtered search into a match_all over the whole index".
//! The query string had no such guard, so the same mistake one layer out was
//! invisible. It is reported now too, which is what the last test pins.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, EngineOptions, MemEngine, TantivyEngine};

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
    seed(app()).await
}

async fn seed(app: Router) -> Router {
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
        assert_eq!(st, StatusCode::CREATED, "seed {i}: {body}");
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
    let notes = body["wagon_notes"].as_array().cloned().unwrap_or_default();
    assert!(
        notes.iter().any(|n| n["key"] == json!("?sixe")),
        "a misspelt `size` silently returned the default page: {body}"
    );
}

// --- `_count`, where a dropped filter reads as a number ----------------

#[tokio::test]
async fn a_uri_query_on_count_is_refused_rather_than_counting_everything() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/t/_count?q=title:doc1", json!({})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "`?q=` on a count was dropped, so a narrowed count returned the \
         whole index's total and looked like an answer: {body}"
    );
}

#[tokio::test]
async fn count_still_counts_a_body_query() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "POST",
        "/t/_count",
        json!({"query": {"match": {"title": "doc1"}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["count"], json!(1), "{body}");
}

#[tokio::test]
async fn an_unread_parameter_on_count_is_reported() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_count?rooting=x", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["count"], json!(12), "{body}");
    let notes = body["wagon_notes"].as_array().cloned().unwrap_or_default();
    assert!(
        notes.iter().any(|n| n["key"] == json!("?rooting")),
        "{body}"
    );
}

// --- `?_source=` on a get, the short spelling that did nothing ---------

#[tokio::test]
async fn source_false_leaves_the_body_out() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/t/_doc/1?_source=false", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["found"], json!(true), "{body}");
    assert!(
        body.get("_source").is_none(),
        "a caller that asked not to be sent the body was sent it: {body}"
    );
}

#[tokio::test]
async fn source_with_a_field_list_narrows_the_body() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/t/_doc/1?_source=title", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let src = body["_source"].as_object().cloned().unwrap_or_default();
    assert!(src.contains_key("title"), "{body}");
    assert!(
        !src.contains_key("n"),
        "`?_source=title` returned every field, while `_source_includes=title` \
         beside it did not -- two spellings of one instruction disagreeing: {body}"
    );
}

#[tokio::test]
async fn source_true_is_the_default_and_keeps_the_body() {
    let app = seeded().await;
    let (_, body) = json_call(&app, "GET", "/t/_doc/1?_source=true", json!({})).await;
    assert!(body["_source"]["title"].is_string(), "{body}");
}

#[tokio::test]
async fn the_long_spelling_still_works_alongside_it() {
    let app = seeded().await;
    let (_, body) = json_call(&app, "GET", "/t/_doc/1?_source_includes=title", json!({})).await;
    let src = body["_source"].as_object().cloned().unwrap_or_default();
    assert!(
        src.contains_key("title") && !src.contains_key("n"),
        "{body}"
    );
}

// --- the endpoint where guessing again is expensive --------------------

#[tokio::test]
async fn a_uri_query_on_delete_by_query_is_refused_by_name() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "POST", "/t/_delete_by_query?q=title:doc1", json!({})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let reason = body["error"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("Lucene query string"),
        "the refusal should name the problem, not report a parse error on \
         the empty body: {body}"
    );
    // And nothing was deleted.
    let (_, count) = json_call(&app, "POST", "/t/_count", json!({})).await;
    assert_eq!(count["count"], json!(12), "{count}");
}

// --- `_bulk`, which had the same typo hole --------------------------------

async fn ndjson(app: &Router, uri: &str, lines: &[&str]) -> (StatusCode, Value) {
    let mut body = lines.join("\n");
    body.push('\n');
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-ndjson")
        .body(Body::from(body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

#[tokio::test]
async fn a_misspelt_refresh_on_bulk_is_refused_not_quietly_skipped() {
    let app = seeded().await;
    let (st, body) = ndjson(
        &app,
        "/t/_bulk?refresh=ture",
        &[r#"{"index":{"_id":"99"}}"#, r#"{"title":"typo","n":99}"#],
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "`?refresh=ture` fell through to no refresh at all, so the batch was \
         written and left unsearchable with a 200: {body}"
    );
}

/// The refusal has to come before the writes, or a rejected batch is a
/// half-applied one.
#[tokio::test]
async fn a_bulk_refused_over_its_query_string_writes_nothing() {
    let app = seeded().await;
    let (st, _) = ndjson(
        &app,
        "/t/_bulk?refresh=ture",
        &[r#"{"index":{"_id":"99"}}"#, r#"{"title":"typo","n":99}"#],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, body) = json_call(&app, "GET", "/t/_doc/99", json!({})).await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "the refused batch was applied anyway: {body}"
    );
}

#[tokio::test]
async fn a_good_refresh_on_bulk_still_works() {
    let app = seeded().await;
    let (st, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"index":{"_id":"99"}}"#, r#"{"title":"typo","n":99}"#],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["errors"], json!(false), "{body}");
    let (st, _) = json_call(&app, "GET", "/t/_doc/99", json!({})).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn refresh_false_on_bulk_is_accepted() {
    let app = seeded().await;
    let (st, body) = ndjson(
        &app,
        "/t/_bulk?refresh=false",
        &[r#"{"index":{"_id":"98"}}"#, r#"{"title":"nf","n":98}"#],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["errors"], json!(false), "{body}");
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
        body.get("wagon_notes").is_none(),
        "ordinary parameters should not be reported as ignored: {body}"
    );
}

/// `max_docs` was read past, so "delete at most one" deleted every match.
#[tokio::test]
async fn a_delete_by_query_told_to_stop_early_deletes_nothing() {
    let app = seeded().await;
    let all = json!({"match_all": {}});
    for (uri, body) in [
        ("", json!({"query": all, "max_docs": 1})),
        ("", json!({"query": all, "size": 1})),
        ("", json!({"query": all, "slice": {"id": 0, "max": 2}})),
        ("?max_docs=1", json!({"query": all})),
        ("?routing=a", json!({"query": all})),
        ("?terminate_after=1", json!({"query": all})),
        ("?wait_for_completion=false", json!({"query": all})),
    ] {
        let uri = format!("/t/_delete_by_query{uri}");
        let (st, out) = json_call(&app, "POST", &uri, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} {body}: {out}");
        let (_, count) = json_call(&app, "POST", "/t/_count", json!({})).await;
        assert_eq!(count["count"], json!(12), "{uri} {body}");
    }
    // What only says how to go about it is still taken.
    let (st, out) = json_call(
        &app,
        "POST",
        "/t/_delete_by_query?refresh=true&conflicts=proceed&slices=auto&scroll_size=5",
        json!({"query": {"range": {"n": {"gte": 0}}}}),
    )
    .await;
    assert_eq!((st, &out["deleted"]), (StatusCode::OK, &json!(12)), "{out}");
    let (_, count) = json_call(&app, "POST", "/t/_count", json!({})).await;
    assert_eq!(count["count"], json!(0));
}

/// A misspelt `query` counted the whole index.
#[tokio::test]
async fn a_count_body_holds_a_query_and_nothing_else() {
    let app = seeded().await;
    for body in [
        json!({"quary": {"term": {"n": 1}}}),
        json!({"min_score": 2}),
    ] {
        let (st, out) = json_call(&app, "POST", "/t/_count", body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {out}");
    }
}

/// Options that choose what is copied, ignored, copied everything.
#[tokio::test]
async fn a_reindex_that_would_copy_something_else_is_refused() {
    // The engine in memory cannot scroll, so it refuses every reindex.
    let dir = tempfile::tempdir().unwrap();
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open");
    let app = seed(router(AppState::new(Arc::new(engine)))).await;
    let (st, _) = json_call(
        &app,
        "PUT",
        "/u",
        json!({"mappings": {"properties": {"n": {"type": "long"}, "title": {"type": "text"}}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    for (uri, body) in [
        (
            "",
            json!({"source": {"index": "t", "_source": ["n"]}, "dest": {"index": "u"}}),
        ),
        (
            "",
            json!({"source": {"index": "t", "slice": {"id": 0, "max": 2}}, "dest": {"index": "u"}}),
        ),
        (
            "",
            json!({"size": 1, "source": {"index": "t"}, "dest": {"index": "u"}}),
        ),
        (
            "?max_docs=1",
            json!({"source": {"index": "t"}, "dest": {"index": "u"}}),
        ),
    ] {
        let (st, out) = json_call(&app, "POST", &format!("/_reindex{uri}"), body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} {body}: {out}");
    }
    let (_, count) = json_call(&app, "POST", "/u/_count", json!({})).await;
    assert_eq!(count["count"], json!(0));

    let all = json!({"source": {"index": "t"}, "dest": {"index": "u"}});
    let (st, out) = json_call(&app, "POST", "/_reindex?refresh=true", all).await;
    assert_eq!((st, &out["created"]), (StatusCode::OK, &json!(12)), "{out}");
}

/// A note is enough for a key that leaves something out. It is not for one that
/// changes which documents come back.
#[tokio::test]
async fn a_search_option_that_would_change_the_hits_is_refused() {
    let app = seeded().await;
    for (key, value) in [
        ("collapse", json!({"field": "n"})),
        ("rescore", json!({"window_size": 5, "query": {}})),
        ("rescore", json!([{"window_size": 5, "query": {}}])),
        ("knn", json!({"field": "v", "query_vector": [1.0], "k": 1})),
        ("slice", json!({"id": 0, "max": 2})),
        ("indices_boost", json!([{"t": 2.0}])),
        ("pit", json!({"id": "x"})),
        ("search_pipeline", json!("p")),
    ] {
        for uri in ["/t/_search", "/t/_search?scroll=1m"] {
            let (st, out) = json_call(&app, "POST", uri, json!({ key: value })).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} {key}: {out}");
            let reason = out["error"]["reason"].as_str().unwrap_or_default();
            assert!(reason.contains(&format!("`{key}`")), "{out}");
        }
    }
    let (st, out) = json_call(&app, "POST", "/t/_search", json!({"fields": ["n"]})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["wagon_notes"][0]["key"], "fields", "{out}");
}
