//! An Elasticsearch `update` merges. This one replaced.
//!
//! `POST /{index}/_bulk` with an `update` action sends the fields to change
//! under `doc`. Elasticsearch merges them into the document that is there.
//! Wagon routed `Action::Update` through the same arm as `index` and `create`,
//! which builds a document out of the body and writes it whole -- so changing
//! one field deleted every field the caller had not named.
//!
//! It did it quietly. The response was `"result": "updated"` with
//! `errors: false` and HTTP 201, which is what a client checks, so a migration
//! that bulk-loaded a corpus and then touched one field per document would
//! destroy the corpus and report success on every line.
//!
//! These tests pin the merge itself, the two ways an update may meet a
//! document that is not there, and the response fields a client reads back,
//! because a fix to any one of those alone would leave the others wrong.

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

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: &str,
    ctype: &str,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", ctype)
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

async fn json_call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, method, uri, &body.to_string(), "application/json").await
}

async fn ndjson(app: &Router, uri: &str, lines: &[&str]) -> (StatusCode, Value) {
    let mut body = lines.join("\n");
    body.push('\n');
    send(app, "POST", uri, &body, "application/x-ndjson").await
}

/// An index with a field that is deliberately not stored, so these tests also
/// cover the half of the fix that lives under the route: the update reads the
/// document store, not a reconstruction from the index.
async fn seeded() -> Router {
    let app = app();
    let (st, _) = json_call(
        &app,
        "PUT",
        "/v1/indices/t",
        json!({"fields": [
            {"name": "id", "type": "keyword"},
            {"name": "title", "type": "text"},
            {"name": "body", "type": "text", "stored": false},
            {"name": "n", "type": "i64"}
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "index create");
    let (st, _) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[
            r#"{"index":{"_id":"1"}}"#,
            r#"{"id":"1","title":"hello","body":"the body","n":7}"#,
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "seed");
    app
}

async fn source(app: &Router, id: &str) -> Value {
    let (_, body) = json_call(app, "GET", &format!("/t/_doc/{id}"), json!({})).await;
    body["_source"].clone()
}

#[tokio::test]
async fn a_bulk_update_changes_one_field_and_keeps_the_rest() {
    let app = seeded().await;
    let (st, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"update":{"_id":"1"}}"#, r#"{"doc":{"n":99}}"#],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["errors"], json!(false), "{body}");

    let src = source(&app, "1").await;
    assert_eq!(src["n"], json!(99), "the field asked for did not change");
    // The bug: these were gone, and nothing in the response said so.
    assert_eq!(
        src["title"],
        json!("hello"),
        "a field the update never mentioned was dropped: {src}"
    );
    assert_eq!(src["id"], json!("1"), "the id field was dropped: {src}");
}

/// The id field is the one field an update must not try to write: the shared
/// write path puts it into every document, and the engine refuses a write to
/// it, so leaving it in the ops made every ordinary update fail.
#[tokio::test]
async fn an_update_that_never_mentions_the_id_is_not_refused_over_it() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[
            r#"{"update":{"_id":"1"}}"#,
            r#"{"doc":{"title":"changed"}}"#,
        ],
    )
    .await;
    assert_eq!(
        body["errors"],
        json!(false),
        "an update that only set `title` was refused: {body}"
    );
    assert_eq!(source(&app, "1").await["title"], json!("changed"));
}

#[tokio::test]
async fn the_update_endpoint_takes_the_shape_elasticsearch_sends() {
    let app = seeded().await;
    // This route was wired to the handler that indexes a whole document, so
    // the body was read as a document with a field called `doc` holding an
    // object, and the caller was told to flatten it or declare it.
    let (st, body) = json_call(
        &app,
        "POST",
        "/t/_update/1?refresh=true",
        json!({"doc": {"n": 42}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["result"], json!("updated"), "{body}");
    let src = source(&app, "1").await;
    assert_eq!(src["n"], json!(42));
    assert_eq!(src["title"], json!("hello"), "{src}");
}

#[tokio::test]
async fn updating_a_document_that_is_not_there_fails_rather_than_creating_one() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"update":{"_id":"ghost"}}"#, r#"{"doc":{"n":1}}"#],
    )
    .await;
    assert_eq!(body["errors"], json!(true), "{body}");
    let item = &body["items"][0]["update"];
    assert_eq!(item["status"], json!(404), "{item}");
    assert_eq!(
        item["error"]["type"],
        json!("document_missing_exception"),
        "{item}"
    );
}

/// `doc_as_upsert` was read out of the line and then thrown away by an
/// `.and(None)` that is None whatever the flag says, so asking for an upsert
/// did nothing and the line failed.
#[tokio::test]
async fn doc_as_upsert_creates_the_document() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[
            r#"{"update":{"_id":"fresh"}}"#,
            r#"{"doc":{"id":"fresh","title":"new","n":1},"doc_as_upsert":true}"#,
        ],
    )
    .await;
    assert_eq!(body["errors"], json!(false), "{body}");
    let src = source(&app, "fresh").await;
    assert_eq!(src["title"], json!("new"), "{src}");
    assert_eq!(src["n"], json!(1), "{src}");
}

/// The bulk item used to carry the literal `_version: 1` on every line, and
/// 201 on everything but a delete. A client that reads the version back for
/// optimistic concurrency was handed 1 for a document on its third revision.
#[tokio::test]
async fn the_response_reports_the_version_and_what_the_write_actually_did() {
    let app = seeded().await;

    let reindex = [
        r#"{"index":{"_id":"1"}}"#,
        r#"{"id":"1","title":"again","n":7}"#,
    ];
    let (_, body) = ndjson(&app, "/t/_bulk?refresh=true", &reindex).await;
    let item = &body["items"][0]["index"];
    assert_eq!(
        item["_version"],
        json!(2),
        "version did not advance: {item}"
    );
    assert_eq!(
        item["result"],
        json!("updated"),
        "indexing over a document that existed is not a create: {item}"
    );
    assert_eq!(item["status"], json!(200), "{item}");

    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"update":{"_id":"1"}}"#, r#"{"doc":{"n":5}}"#],
    )
    .await;
    let item = &body["items"][0]["update"];
    assert_eq!(item["_version"], json!(3), "{item}");
    assert_eq!(item["status"], json!(200), "{item}");

    // A create still says so.
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"index":{"_id":"2"}}"#, r#"{"id":"2","title":"two"}"#],
    )
    .await;
    let item = &body["items"][0]["index"];
    assert_eq!(item["_version"], json!(1), "{item}");
    assert_eq!(item["result"], json!("created"), "{item}");
    assert_eq!(item["status"], json!(201), "{item}");
}

/// `create` is the action that exists in order to refuse. It shared the arm
/// with `index`, which replaces, so it overwrote and reported success -- and
/// the client that relies on it most is the one replaying a bulk file to
/// recover from a partial failure, which would destroy whatever had been
/// written since.
#[tokio::test]
async fn create_refuses_an_id_that_is_already_there() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[
            r#"{"create":{"_id":"1"}}"#,
            r#"{"id":"1","title":"clobbered"}"#,
        ],
    )
    .await;
    assert_eq!(body["errors"], json!(true), "{body}");
    let item = &body["items"][0]["create"];
    assert_eq!(item["status"], json!(409), "{item}");
    assert_eq!(
        item["error"]["type"],
        json!("version_conflict_engine_exception"),
        "a losing `create` is a version conflict, not an existing index: {item}"
    );
    assert_eq!(
        source(&app, "1").await["title"],
        json!("hello"),
        "the document was overwritten by a `create` that should have been refused"
    );
}

/// `index` still replaces. The fix above must not have turned every write
/// into a create.
#[tokio::test]
async fn index_still_replaces_what_is_there() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[
            r#"{"index":{"_id":"1"}}"#,
            r#"{"id":"1","title":"replaced"}"#,
        ],
    )
    .await;
    assert_eq!(body["errors"], json!(false), "{body}");
    assert_eq!(source(&app, "1").await["title"], json!("replaced"));
}

/// Deleting something already gone is the ordinary outcome of idempotent
/// cleanup. Elasticsearch says `not_found` with 404 and leaves `errors`
/// false; this failed the item and flipped `errors`, so a client retrying its
/// own cleanup saw the whole batch fail over work that was already done.
#[tokio::test]
async fn deleting_a_document_that_is_gone_is_not_a_failed_batch() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"delete":{"_id":"ghost"}}"#],
    )
    .await;
    assert_eq!(
        body["errors"],
        json!(false),
        "a delete of a missing document failed the batch: {body}"
    );
    let item = &body["items"][0]["delete"];
    assert_eq!(item["result"], json!("not_found"), "{item}");
    assert_eq!(item["status"], json!(404), "{item}");
    assert!(
        item["error"].is_null(),
        "it carried an error object as well: {item}"
    );
}

#[tokio::test]
async fn deleting_a_document_that_is_there_still_reports_deleted() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk?refresh=true",
        &[r#"{"delete":{"_id":"1"}}"#],
    )
    .await;
    assert_eq!(body["errors"], json!(false), "{body}");
    let item = &body["items"][0]["delete"];
    assert_eq!(item["result"], json!("deleted"), "{item}");
    assert_eq!(item["status"], json!(200), "{item}");
    // No version to report on a delete, so the key is left out rather than
    // being handed to the client as JSON null.
    assert!(
        item.get("_version").is_none(),
        "_version was emitted as null: {item}"
    );
}

/// A 404 from `GET /{index}/_doc/{id}` is a document response, not an error.
/// Every official Elasticsearch client reads `found` off it to tell absent
/// from broken. The envelope middleware rewrote every non-2xx into an error
/// body, so `found` never arrived and the client was told, with
/// `illegal_argument_exception`, that its request was malformed.
#[tokio::test]
async fn getting_a_document_that_is_not_there_says_found_false() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/t/_doc/absent", json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["found"], json!(false), "{body}");
    assert!(body["error"].is_null(), "it came back as an error: {body}");
}

/// The same middleware must still turn a real failure into an error envelope.
#[tokio::test]
async fn a_real_failure_is_still_an_error_envelope() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "GET", "/nosuch/_doc/1", json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        body["error"]["type"],
        json!("index_not_found_exception"),
        "{body}"
    );
    assert!(body["found"].is_null(), "{body}");
}

#[tokio::test]
async fn deleting_one_document_that_is_gone_is_a_result_not_an_error() {
    let app = seeded().await;
    let (st, body) = json_call(&app, "DELETE", "/t/_doc/absent", json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["result"], json!("not_found"), "{body}");
    assert!(body["error"].is_null(), "{body}");

    let (st, body) = json_call(&app, "DELETE", "/t/_doc/1", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["result"], json!("deleted"), "{body}");
}

/// `PUT /{index}/_create/{id}` is the single-document idempotent insert. It
/// was not routed at all, so it answered `no such route` while `_doc/{id}`
/// next to it worked.
#[tokio::test]
async fn the_create_endpoint_exists_and_refuses_a_taken_id() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_create/new?refresh=true",
        json!({"id": "new", "title": "fresh"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], json!("created"), "{body}");

    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_create/new",
        json!({"id": "new", "title": "second"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    // The envelope used to map this a second time. `es_error_type` only knows
    // Wagon names, so an Elasticsearch name fell through to the catch-all and
    // the handler's answer was replaced with `illegal_argument_exception`.
    assert_eq!(
        body["error"]["type"],
        json!("version_conflict_engine_exception"),
        "the envelope re-mapped an error that was already correct: {body}"
    );
    assert_eq!(source(&app, "new").await["title"], json!("fresh"));
}
