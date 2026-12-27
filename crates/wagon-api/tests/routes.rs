//! Route tests: the router driven directly with `tower::ServiceExt::oneshot`,
//! over an in-memory engine. Each route group gets a happy path and an error
//! path, and every error assertion checks the envelope as well as the status.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, MemEngine};

fn app() -> Router {
    router(AppState::new(Arc::new(MemEngine::new())))
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    raw(
        app,
        method,
        uri,
        body.map(|b| b.to_string()),
        "application/json",
    )
    .await
}

async fn raw(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<String>,
    content_type: &str,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type);
    let req = match body {
        Some(b) => req.body(Body::from(b)).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, json)
}

fn schema() -> Value {
    json!({
        "fields": [
            {"name": "id", "type": "keyword"},
            {"name": "title", "type": "text"},
            {"name": "lang", "type": "keyword", "fast": true},
            {"name": "views", "type": "i64", "fast": true}
        ],
        "counters": [{"name": "likes", "type": "i64", "default": 0.0}]
    })
}

/// Every error body must look the same, whatever produced it.
fn assert_error(body: &Value, etype: &str) {
    let err = body
        .get("error")
        .unwrap_or_else(|| panic!("no error key in {body}"));
    assert_eq!(err["type"], etype, "wrong error type in {body}");
    assert!(
        err["message"]
            .as_str()
            .map(|m| !m.is_empty())
            .unwrap_or(false),
        "empty error message in {body}"
    );
    assert_eq!(
        err.as_object().unwrap().len(),
        2,
        "error detail must be exactly type+message: {body}"
    );
}

async fn with_index() -> Router {
    let app = app();
    let (status, _) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::CREATED);
    app
}

// ------------------------------------------------------------ index routes ---

#[tokio::test]
async fn index_lifecycle() {
    let app = app();

    let (status, body) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["index"], "posts");
    assert_eq!(body["created"], true);

    // Identical schema again: no-op, not a conflict.
    let (status, _) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, "GET", "/v1/indices/posts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["schema"]["name"], "posts");
    assert_eq!(body["stats"]["num_docs"], 0);

    let (status, body) = call(&app, "GET", "/v1/indices", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["indices"], json!(["posts"]));

    let (status, _) = call(&app, "DELETE", "/v1/indices/posts", None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, "GET", "/v1/indices/posts", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "index_not_found");
}

#[tokio::test]
async fn conflicting_schema_is_409() {
    let app = with_index().await;
    let other = json!({"fields": [{"name": "other", "type": "text"}]});
    let (status, body) = call(&app, "PUT", "/v1/indices/posts", Some(other)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "already_exists");
}

#[tokio::test]
async fn malformed_schema_is_400() {
    let app = app();
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(json!({"fields": "not a list"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn unknown_route_is_404_in_the_same_envelope() {
    let app = app();
    let (status, body) = call(&app, "GET", "/v1/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
}

// ------------------------------------------------------------ write routes ---

#[tokio::test]
async fn index_doc_update_counters_and_delete() {
    let app = with_index().await;

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?refresh=true",
        Some(json!({"id": "p1", "title": "hello world", "lang": "en"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["result"], "created");
    assert_eq!(body["id"], "p1");
    assert_eq!(body["version"], 1);

    // Re-indexing the same id replaces it.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?refresh=true",
        Some(json!({"id": "p1", "title": "hello again", "lang": "en"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"], "updated");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_update?refresh=true",
        Some(json!({"id": "p1", "ops": [{"kind": "set", "field": "lang", "value": "te"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"], "updated");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 3}]})),
    )
    .await;
    // 201: nothing had counted `p1` before, so this started the record.
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], "created");

    let (status, body) = call(&app, "GET", "/v1/indices/posts/_doc/p1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["found"], true);
    assert_eq!(body["source"]["lang"], "te");

    let (status, _) = call(
        &app,
        "DELETE",
        "/v1/indices/posts/_doc/p1?refresh=true",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, "GET", "/v1/indices/posts/_doc/p1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "doc_not_found");
}

#[tokio::test]
async fn write_to_missing_index_is_404() {
    let app = app();
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/ghost/_doc",
        Some(json!({"id": "p1"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "index_not_found");
}

#[tokio::test]
async fn update_without_a_document_or_upsert_is_404() {
    let app = with_index().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_update",
        Some(json!({"id": "missing", "ops": [{"kind": "unset", "field": "x"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "doc_not_found");
}

#[tokio::test]
async fn upsert_creates_the_document() {
    let app = with_index().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_update?refresh=true",
        Some(json!({
            "id": "p9",
            "ops": [{"kind": "incr", "field": "views", "by": 1}],
            "upsert": {"id": "p9", "title": "fresh", "lang": "en"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["result"], "created");
}

#[tokio::test]
async fn create_if_absent_conflicts_on_the_second_try() {
    let app = with_index().await;
    let doc = json!({"id": "p1", "title": "once", "lang": "en"});
    let (status, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?if_version=0",
        Some(doc.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?if_version=0",
        Some(doc),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "already_exists");
}

#[tokio::test]
async fn compare_and_set_on_a_stale_version_is_409() {
    let app = with_index().await;
    let doc = json!({"id": "p1", "title": "v1", "lang": "en"});
    call(&app, "POST", "/v1/indices/posts/_doc", Some(doc.clone())).await;

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?if_version=99",
        Some(doc),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "version_conflict");
}

/// `?if_version=` was read on `_doc` and silently dropped on `_update`, so a
/// guarded read-modify-write ran unguarded and said it had worked.
#[tokio::test]
async fn an_update_honours_if_version() {
    let app = with_index().await;
    call(
        &app,
        "POST",
        "/v1/indices/posts/_doc",
        Some(json!({"id": "p1", "title": "v1", "lang": "en"})),
    )
    .await;
    let ops = json!({"id": "p1", "ops": [{"kind": "set", "field": "title", "value": "v2"}]});

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_update?if_version=99",
        Some(ops.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, "version_conflict");

    // The document is untouched, which is the point of refusing.
    let (_, got) = call(&app, "GET", "/v1/indices/posts/_doc/p1", None).await;
    assert_eq!(got["source"]["title"], json!("v1"), "{got}");

    // And the current version is still accepted.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_update?if_version=1",
        Some(ops),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The same omission on `DELETE _doc/{id}`.
#[tokio::test]
async fn a_delete_honours_if_version() {
    let app = with_index().await;
    call(
        &app,
        "POST",
        "/v1/indices/posts/_doc",
        Some(json!({"id": "p1", "title": "v1", "lang": "en"})),
    )
    .await;

    let (status, body) = call(
        &app,
        "DELETE",
        "/v1/indices/posts/_doc/p1?if_version=99",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, "version_conflict");

    let (status, _) = call(&app, "GET", "/v1/indices/posts/_doc/p1", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the refused delete removed it anyway"
    );

    let (status, body) = call(
        &app,
        "DELETE",
        "/v1/indices/posts/_doc/p1?if_version=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn bad_refresh_value_is_rejected() {
    let app = with_index().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?refresh=maybe",
        Some(json!({"id": "p1"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn refresh_wait_for_gives_read_your_writes() {
    let app = with_index().await;
    let (status, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc?refresh=wait_for",
        Some(json!({"id": "p1", "title": "visible", "lang": "en"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_count",
        Some(json!({"query": {"type": "match_all"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
}

// -------------------------------------------------------------------- bulk ---

#[tokio::test]
async fn bulk_applies_good_items_and_reports_the_bad_one() {
    let app = with_index().await;
    let ndjson = [
        r#"{"op":"index","doc":{"id":"b1","title":"first","lang":"en"}}"#,
        r#"{"op":"index","doc":{"id":"b2","title":"second","lang":"te"}}"#,
        r#"not json at all"#,
        r#"{"op":"delete","id":"never-existed"}"#,
        r#"{"op":"counters","id":"b1","ops":[{"kind":"incr","name":"likes","by":5}]}"#,
    ]
    .join("\n");

    let (status, body) = raw(
        &app,
        "POST",
        "/v1/indices/posts/_bulk?refresh=true",
        Some(ndjson),
        "application/x-ndjson",
    )
    .await;

    assert_eq!(status, StatusCode::OK, "a bad item must not fail the batch");
    assert_eq!(body["errors"], true);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["status"], 201);
    assert_eq!(items[0]["id"], "b1");
    assert_eq!(items[1]["status"], 201);
    assert_eq!(items[2]["status"], 400);
    assert_eq!(items[2]["error"]["type"], "bad_request");
    assert_eq!(items[3]["status"], 404);
    assert_eq!(items[3]["error"]["type"], "doc_not_found");
    // 201: the counter op started `b1`'s counter record rather than adding
    // to one.
    assert_eq!(items[4]["status"], 201);

    // The good items really landed.
    let (_, body) = call(&app, "POST", "/v1/indices/posts/_count", Some(json!({}))).await;
    assert_eq!(body["count"], 2);
}

#[tokio::test]
async fn empty_bulk_is_400() {
    let app = with_index().await;
    let (status, body) = raw(
        &app,
        "POST",
        "/v1/indices/posts/_bulk",
        Some("\n\n".to_string()),
        "application/x-ndjson",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

// ------------------------------------------------------------- read routes ---

async fn seeded() -> Router {
    let app = with_index().await;
    for (id, title, lang, views) in [
        ("p1", "hello world", "en", 10),
        ("p2", "hello there", "en", 5),
        ("p3", "నమస్తే ప్రపంచం", "te", 1),
    ] {
        let (status, _) = call(
            &app,
            "POST",
            "/v1/indices/posts/_doc",
            Some(json!({"id": id, "title": title, "lang": lang, "views": views})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    call(&app, "POST", "/v1/indices/posts/_refresh", None).await;
    app
}

#[tokio::test]
async fn search_filters_sorts_aggregates_and_collapses() {
    let app = seeded().await;

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {"type": "match", "field": "title", "text": "hello"},
            "sort": [{"field": "views", "desc": true}],
            "aggs": {"by_lang": {"type": "terms", "field": "lang"}},
            "size": 10
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["hits"][0]["id"], "p1");
    assert_eq!(body["timed_out"], false);
    assert_eq!(body["aggs"]["by_lang"]["buckets"][0]["key"], "en");
    assert_eq!(body["aggs"]["by_lang"]["buckets"][0]["doc_count"], 2);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {"type": "match_all"},
            "collapse": {"field": "lang", "inner_hits": 1},
            "sort": [{"field": "views", "desc": true}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["hits"].as_array().unwrap().len(),
        2,
        "one hit per lang"
    );
    assert_eq!(body["hits"][0]["inner_hits"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn search_index_must_match_the_path() {
    let app = seeded().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({"index": "other", "query": {"type": "match_all"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn search_on_a_missing_index_is_404() {
    let app = app();
    let (status, body) = call(&app, "POST", "/v1/indices/ghost/_search", Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "index_not_found");
}

/// `wagon-expr` is wired in, so a ranking expression ranks rather than 400ing.
/// `p2` has four likes and `p1` none, so the expression has to reorder them
/// against the document order the match-all query produces.
#[tokio::test]
async fn ranking_expressions_rank() {
    let app = seeded().await;
    let (status, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters?refresh=true",
        Some(json!({"id": "p2", "ops": [{"kind": "incr", "name": "likes", "by": 4}]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {
                "type": "script_score",
                "query": {"type": "match_all"},
                "expr": "1.0 + saturation(counter(\"likes\"), 4.0)"
            },
            "sort": [{"field": "_score", "desc": true}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"][0]["id"], "p2", "{body}");
    // 1.0 + 4/(4+4) = 1.5 for p2; 1.0 for everything else.
    assert!(
        (body["hits"][0]["score"].as_f64().unwrap() - 1.5).abs() < 1e-5,
        "{body}"
    );
    assert!(
        (body["hits"][1]["score"].as_f64().unwrap() - 1.0).abs() < 1e-5,
        "{body}"
    );

    // A filter expression is the same machinery read as a boolean.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {
                "type": "script_filter",
                "query": {"type": "match_all"},
                "expr": "counter(\"likes\") > 0"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["hits"][0]["id"], "p2");

    // And sorting on `_expr` compiles the same source.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {"type": "match_all"},
            "sort": [{"field": "_expr", "expr": "counter(\"likes\")", "desc": true}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"][0]["id"], "p2", "{body}");

    // Source that does not parse is still a 400 with the `expr` envelope.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({
            "query": {"type": "script_score", "query": {"type": "match_all"}, "expr": "1 +"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, "expr");
}

#[tokio::test]
async fn count_analyze_explain_and_mget() {
    let app = seeded().await;

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_count",
        Some(json!({"query": {"type": "term", "field": "lang", "value": "en"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 2);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_analyze",
        Some(json!({"text": "Hello, World", "field": "title"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tokens"][0]["token"], "hello");
    assert_eq!(body["tokens"][1]["position"], 1);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_analyze",
        Some(json!({"text": "x", "field": "nope"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_explain",
        Some(json!({"id": "p1", "query": {"type": "match", "field": "title", "text": "hello"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["matched"], true);
    assert!(body["score"].as_f64().unwrap() > 0.0);
    assert_eq!(body["explanation"]["kind"], "match");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_explain",
        Some(json!({"id": "ghost"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "doc_not_found");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_mget",
        Some(json!({"ids": ["p1", "ghost"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["docs"][0]["found"], true);
    assert_eq!(body["docs"][1]["found"], false);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_mget",
        Some(json!({"ids": []})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn search_as_you_type_matches_the_last_token_as_a_prefix() {
    let app = seeded().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({"query": {"type": "phrase_prefix", "field": "title", "text": "hello wor"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["hits"][0]["id"], "p1");
}

// ----------------------------------------------------------- named queries ---

fn feed_template() -> Value {
    json!({
        "index": "posts",
        "description": "Ranked feed",
        "defaults": {"lang": "en", "size": 10},
        "template": {
            "query": {
                "type": "bool",
                "must": [{"type": "match", "field": "title", "text": "{{q}}"}],
                "filter": [{"type": "term", "field": "lang", "value": "{{lang}}"}]
            },
            "sort": [{"field": "views", "desc": true}],
            "size": "{{size}}"
        }
    })
}

#[tokio::test]
async fn named_query_registers_and_binds_parameters() {
    let app = seeded().await;

    let (status, body) = call(&app, "PUT", "/v1/q/feed", Some(feed_template())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = call(&app, "GET", "/v1/q/feed?q=hello&size=1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "both english hellos match");
    assert_eq!(
        body["hits"].as_array().unwrap().len(),
        1,
        "size from the query string overrides the template"
    );
    assert_eq!(body["hits"][0]["id"], "p1", "sorted by views descending");

    // A default fills in for an unsupplied parameter; overriding it re-filters.
    let (status, body) = call(&app, "GET", "/v1/q/feed?q=నమస్తే&lang=te", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["hits"][0]["id"], "p3");

    let (status, body) = call(&app, "GET", "/v1/q", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["queries"][0]["name"], "feed");
}

#[tokio::test]
async fn named_query_with_an_unbound_parameter_is_400() {
    let app = seeded().await;
    call(&app, "PUT", "/v1/q/feed", Some(feed_template())).await;
    let (status, body) = call(&app, "GET", "/v1/q/feed", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn unknown_named_query_is_404() {
    let app = app();
    let (status, body) = call(&app, "GET", "/v1/q/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its own type, not `doc_not_found`: a template nobody registered and a
    // document that is not there mean opposite things to a client.
    assert_error(&body, "query_not_found");
}

#[tokio::test]
async fn named_query_template_is_validated_at_registration() {
    let app = seeded().await;
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/q/broken",
        Some(json!({"index": "posts", "template": {"query": {"type": "no_such_query"}}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn named_query_can_be_deleted() {
    let app = seeded().await;
    call(&app, "PUT", "/v1/q/feed", Some(feed_template())).await;
    let (status, body) = call(&app, "DELETE", "/v1/q/feed", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], true);
    let (status, _) = call(&app, "GET", "/v1/q/feed?q=hello", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// -------------------------------------------------------------- operations ---

#[tokio::test]
async fn healthz_readyz_metrics_and_openapi() {
    let app = app();

    let (status, body) = call(&app, "GET", "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");

    let (status, body) = call(&app, "GET", "/readyz", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], true);

    let (status, _) = call(&app, "GET", "/metrics", None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, "GET", "/openapi.yaml", None).await;
    assert_eq!(status, StatusCode::OK);
    let text = body.as_str().unwrap_or_default();
    assert!(
        text.starts_with("openapi: 3"),
        "openapi.yaml must be served"
    );
}

#[tokio::test]
async fn readyz_is_503_while_recovering() {
    let engine = Arc::new(MemEngine::new().with_ready(false));
    let app = router(AppState::new(engine.clone()));

    let (status, body) = call(&app, "GET", "/readyz", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["ready"], false);

    // Liveness stays green: a recovering process must not be restarted.
    let (status, _) = call(&app, "GET", "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);

    engine.set_ready(true);
    let (status, _) = call(&app, "GET", "/readyz", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn search_timeout_returns_partial_results_not_an_error() {
    let app = seeded().await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(json!({"query": {"type": "match_all"}, "timeout_ms": 1})),
    )
    .await;
    // Either it finished in time or it did not; in both cases the caller gets a
    // 200 with a `timed_out` flag rather than a 504.
    assert_eq!(status, StatusCode::OK);
    assert!(body["timed_out"].is_boolean());
    assert!(body["hits"].is_array());
}

/// Every route in the router has to appear in the hand-written OpenAPI
/// document. Adding a route without documenting it fails here.
#[test]
fn openapi_covers_every_route() {
    let doc = wagon_api::OPENAPI_YAML;
    for path in [
        "/v1",
        "/v1/indices",
        "/v1/indices/{index}",
        "/v1/indices/{index}/_doc",
        "/v1/indices/{index}/_doc/{id}",
        "/v1/indices/{index}/_update",
        "/v1/indices/{index}/_counters",
        "/v1/indices/{index}/_counters/{id}",
        "/v1/indices/{index}/_bulk",
        "/v1/indices/{index}/_refresh",
        "/v1/indices/{index}/_search",
        "/v1/indices/{index}/_count",
        "/v1/indices/{index}/_analyze",
        "/v1/indices/{index}/_explain",
        "/v1/indices/{index}/_mget",
        "/v1/q",
        "/v1/q/{name}",
        "/v1/_snapshot",
        "/healthz",
        "/readyz",
        "/metrics",
        "/openapi.yaml",
    ] {
        assert!(
            doc.contains(&format!("\n  {path}:\n")),
            "openapi.yaml is missing a path entry for {path}"
        );
    }
}

/// `retain` on a repository was accepted and enforced nowhere, which is the
/// one outcome an operator cannot plan around: they set a retention, believe
/// old backups are going away, and learn otherwise from a full disk. It is
/// refused now, and the refusal has to name the field or it is just another
/// opaque 400.
#[tokio::test]
async fn a_repository_retention_is_refused_by_name() {
    let app = app();
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/_snapshot/backups",
        Some(json!({"type": "fs", "settings": {"location": "/mnt/backups"}, "retain": 3})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("retain"), "{message}");
    assert!(
        message.contains("DELETE /v1/_snapshot/{repo}/{name}"),
        "the refusal has to say what to do instead: {message}"
    );

    // And it is the `retain` check that fired, not something the request was
    // going to fail on anyway. The same body without it gets past this point
    // and dies on the in-memory engine having no data directory.
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/_snapshot/backups",
        Some(json!({"type": "fs", "settings": {"location": "/mnt/backups"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["error"]["message"].as_str().unwrap();
    assert!(!message.contains("retain"), "{message}");
}

// ------------------------------------------------------------------ _mget ---

/// Elasticsearch's multi-get: a list of ids, or a list of documents that each
/// say where they are and which fields are wanted.
#[tokio::test]
async fn elasticsearch_mget_answers_each_document_on_its_own() {
    let app = with_index().await;
    for id in ["m1", "m2"] {
        let doc = json!({"title": format!("title {id}"), "lang": "en"});
        call(&app, "PUT", &format!("/posts/_doc/{id}"), Some(doc)).await;
    }

    let ids = json!({"ids": ["m2", "gone", "m1"]});
    let (status, body) = call(&app, "POST", "/posts/_mget?_source=title", Some(ids)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let docs = body["docs"].as_array().unwrap();
    assert_eq!(docs[0]["_id"], "m2");
    assert_eq!(docs[0]["_source"], json!({"title": "title m2"}));
    // The second write to the index, and the first of this document.
    assert_eq!(docs[0]["_seq_no"], json!(2));
    assert_eq!(docs[0]["_version"], json!(1));
    assert_eq!(
        docs[1],
        json!({"_index": "posts", "_id": "gone", "found": false})
    );
    assert_eq!(docs[2]["_id"], "m1");

    let several = json!({"docs": [
        {"_index": "posts", "_id": "m1", "_source": false},
        {"_index": "posts", "_id": "m1", "_source": {"excludes": ["title", "id"]}},
        {"_index": "nowhere", "_id": "m1"},
    ]});
    let (status, body) = call(&app, "POST", "/_mget", Some(several)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["docs"][0]["found"], true);
    assert!(body["docs"][0].get("_source").is_none(), "{body}");
    assert_eq!(body["docs"][1]["_source"], json!({"lang": "en"}));
    assert_eq!(
        body["docs"][2]["error"]["type"],
        "index_not_found_exception"
    );

    for wrong in [
        json!({}),
        json!({"ids": []}),
        json!({"docs": [{"_id": "m1"}]}),
        json!({"docs": [{"_index": "posts", "_id": "m1", "routing": "x"}]}),
    ] {
        let (status, body) = call(&app, "POST", "/_mget", Some(wrong)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

// --------------------------------------------------------------- _msearch ---

/// Several searches in one request body. The property that matters is that
/// one failure does not cost the caller the other answers -- that is the
/// reason to batch at all.
mod msearch {
    use super::*;

    async fn seeded() -> Router {
        let app = with_index().await;
        let ndjson = [
            r#"{"op":"index","doc":{"id":"b1","title":"the long road","lang":"en"}}"#,
            r#"{"op":"index","doc":{"id":"b2","title":"road to nowhere","lang":"en"}}"#,
            r#"{"op":"index","doc":{"id":"b3","title":"quiet river","lang":"te"}}"#,
        ]
        .join("\n");
        let (status, _) = raw(
            &app,
            "POST",
            "/v1/indices/posts/_bulk?refresh=true",
            Some(ndjson),
            "application/x-ndjson",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        app
    }

    async fn msearch(app: &Router, uri: &str, lines: &[&str]) -> (StatusCode, Value) {
        raw(
            app,
            "POST",
            uri,
            Some(lines.join("\n")),
            "application/x-ndjson",
        )
        .await
    }

    #[tokio::test]
    async fn each_search_gets_its_own_answer() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/_msearch",
            &[
                r#"{"index":"posts"}"#,
                r#"{"query":{"match":{"title":"road"}}}"#,
                r#"{"index":"posts"}"#,
                r#"{"query":{"match_all":{}}}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let r = body["responses"].as_array().expect("responses");
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["hits"]["total"]["value"], 2);
        assert_eq!(r[0]["status"], 200);
        assert_eq!(r[1]["hits"]["total"]["value"], 3);
    }

    /// The whole point: a bad index in the middle must not take the good
    /// answers with it, and the request itself still succeeds.
    #[tokio::test]
    async fn one_failure_does_not_lose_the_others() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/_msearch",
            &[
                r#"{"index":"posts"}"#,
                r#"{"query":{"match_all":{}}}"#,
                r#"{"index":"no-such-index"}"#,
                r#"{"query":{"match_all":{}}}"#,
                r#"{"index":"posts"}"#,
                r#"{"query":{"match":{"title":"river"}}}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the batch itself succeeded");
        let r = body["responses"].as_array().expect("responses");
        assert_eq!(r.len(), 3);
        assert_eq!(r[0]["hits"]["total"]["value"], 3);
        assert_eq!(r[1]["status"], 404);
        assert_eq!(r[2]["hits"]["total"]["value"], 1);
    }

    /// Clients read `error.type` and `error.reason`; the native envelope
    /// spells the message `message`, so this is worth pinning.
    #[tokio::test]
    async fn a_failed_search_carries_the_elasticsearch_envelope() {
        let app = seeded().await;
        let (_, body) = msearch(
            &app,
            "/_msearch",
            &[
                r#"{"index":"no-such-index"}"#,
                r#"{"query":{"match_all":{}}}"#,
            ],
        )
        .await;
        let err = &body["responses"][0]["error"];
        assert_eq!(err["type"], "index_not_found_exception");
        assert!(
            err["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("no-such-index"),
            "reason should name the index: {err}"
        );
        assert!(
            err["root_cause"].is_array(),
            "root_cause is part of the shape"
        );
    }

    #[tokio::test]
    async fn the_path_supplies_the_index_when_a_header_omits_it() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/posts/_msearch",
            &[r#"{}"#, r#"{"query":{"match":{"title":"road"}}}"#],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["responses"][0]["hits"]["total"]["value"], 2);
    }

    #[tokio::test]
    async fn a_header_with_no_index_and_no_path_is_that_slots_error() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/_msearch",
            &[r#"{}"#, r#"{"query":{"match_all":{}}}"#],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["responses"][0]["status"], 400);
    }

    /// A body that is not pairs of lines is wrong as a whole, so it is
    /// refused as a whole rather than answered with error slots.
    #[tokio::test]
    async fn a_dangling_header_refuses_the_request() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/_msearch",
            &[
                r#"{"index":"posts"}"#,
                r#"{"query":{"match_all":{}}}"#,
                r#"{"index":"posts"}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("pairs of lines"));
    }

    #[tokio::test]
    async fn a_line_that_is_not_json_refuses_the_request() {
        let app = seeded().await;
        let (status, _) = msearch(
            &app,
            "/_msearch",
            &[r#"{"index":"posts"}"#, r#"not json at all"#],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Wagon searches one index at a time, and says so where the caller can
    /// see which of their searches it applies to.
    #[tokio::test]
    async fn a_list_of_indices_in_a_header_is_refused_in_its_slot() {
        let app = seeded().await;
        let (status, body) = msearch(
            &app,
            "/_msearch",
            &[
                r#"{"index":["posts","other"]}"#,
                r#"{"query":{"match_all":{}}}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["responses"][0]["status"], 400);
        assert!(body["responses"][0]["error"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("one index at a time"));
    }

    #[tokio::test]
    async fn an_empty_body_answers_with_no_responses() {
        let app = seeded().await;
        let (status, body) = msearch(&app, "/_msearch", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["responses"].as_array().expect("responses").len(), 0);
    }
}
