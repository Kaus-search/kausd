//! A conditional write that was not conditional.
//!
//! `if_seq_no` and `if_primary_term` are how every Elasticsearch client does
//! a safe read-modify-write: read the document, note the pair, send them back
//! with the write, and let the server refuse if anything moved in between.
//! Wagon parsed neither. A stale writer -- one holding a version two revisions
//! old -- overwrote the document and was told `200 "result": "updated"`.
//!
//! That is the same shape as the `create` bug beside it: a client asks the
//! server to refuse under a condition, the server does not look at the
//! condition, and the response is indistinguishable from the one it would
//! have sent if the condition had held. The write the client was protecting
//! against is exactly the write that happens.
//!
//! Two halves have to work for the guard to be reachable at all, so both are
//! pinned here: the server has to *emit* `_seq_no` and `_primary_term` on
//! reads and writes, and it has to *honour* them on the way back in. Emitting
//! them without honouring them would be worse than neither.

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

async fn seeded() -> Router {
    let app = app();
    let (st, _) = json_call(
        &app,
        "PUT",
        "/v1/indices/t",
        json!({"fields": [
            {"name": "id", "type": "keyword"},
            {"name": "title", "type": "text"},
            {"name": "n", "type": "i64"}
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "index create");
    let (st, _) = json_call(
        &app,
        "PUT",
        "/t/_doc/1?refresh=true",
        json!({"title": "first", "n": 1}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "seed");
    app
}

async fn get(app: &Router, id: &str) -> Value {
    let (_, body) = json_call(app, "GET", &format!("/t/_doc/{id}"), json!({})).await;
    body
}

// --- the pair has to be readable ------------------------------------------

#[tokio::test]
async fn a_get_carries_the_pair_a_conditional_write_needs() {
    let app = seeded().await;
    let doc = get(&app, "1").await;
    assert_eq!(doc["found"], json!(true));
    assert!(
        doc["_seq_no"].is_u64(),
        "a GET must carry _seq_no, or no client can build a conditional \
         write from it: {doc}"
    );
    assert_eq!(doc["_primary_term"], json!(1), "{doc}");
}

#[tokio::test]
async fn a_write_answers_with_the_pair_too() {
    let app = seeded().await;
    let (_, body) = json_call(&app, "PUT", "/t/_doc/2", json!({"title": "two", "n": 2})).await;
    assert!(
        body["_seq_no"].is_u64(),
        "a write must carry _seq_no, so a client can chain writes without a \
         GET between them: {body}"
    );
    assert_eq!(body["_primary_term"], json!(1), "{body}");
}

#[tokio::test]
async fn the_sequence_number_moves_when_the_document_does() {
    let app = seeded().await;
    let before = get(&app, "1").await["_seq_no"].clone();
    let (_, _) = json_call(&app, "PUT", "/t/_doc/1", json!({"title": "again", "n": 2})).await;
    let after = get(&app, "1").await["_seq_no"].clone();
    assert_ne!(
        before, after,
        "a sequence number that does not move is a guard that never fires"
    );
}

// --- and it has to be honoured --------------------------------------------

#[tokio::test]
async fn a_stale_writer_is_refused_rather_than_allowed_to_overwrite() {
    let app = seeded().await;
    // Two clients read the same document.
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    // The first one writes.
    let (st, _) = json_call(
        &app,
        "PUT",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({"title": "winner", "n": 10}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "the first writer should succeed");
    // The second one is still holding the version it read, which has moved.
    let (st, body) = json_call(
        &app,
        "PUT",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({"title": "loser", "n": 20}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "stale write not refused: {body}");
    assert_eq!(
        body["error"]["type"], "version_conflict_engine_exception",
        "{body}"
    );
    // And the point of all of it: the first writer's change is still there.
    assert_eq!(
        get(&app, "1").await["_source"]["title"],
        json!("winner"),
        "the refused write landed anyway"
    );
}

#[tokio::test]
async fn a_current_writer_is_let_through() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, body) = json_call(
        &app,
        "PUT",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({"title": "fresh", "n": 3}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(get(&app, "1").await["_source"]["title"], json!("fresh"));
}

#[tokio::test]
async fn a_stale_partial_update_is_refused() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, _) = json_call(&app, "POST", "/t/_update/1", json!({"doc": {"n": 99}})).await;
    assert_eq!(st, StatusCode::OK, "the write that moves it on");
    let (st, body) = json_call(
        &app,
        "POST",
        &format!("/t/_update/1?if_seq_no={seq}&if_primary_term=1"),
        json!({"doc": {"n": 5}}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "stale update not refused: {body}");
    assert_eq!(get(&app, "1").await["_source"]["n"], json!(99));
}

#[tokio::test]
async fn a_current_partial_update_is_let_through() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, body) = json_call(
        &app,
        "POST",
        &format!("/t/_update/1?if_seq_no={seq}&if_primary_term=1"),
        json!({"doc": {"n": 42}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(get(&app, "1").await["_source"]["n"], json!(42));
    // The merge still merges: a conditional update is still an update.
    assert_eq!(get(&app, "1").await["_source"]["title"], json!("first"));
}

#[tokio::test]
async fn a_stale_delete_is_refused_and_the_document_survives() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, _) = json_call(&app, "PUT", "/t/_doc/1", json!({"title": "moved", "n": 2})).await;
    assert_eq!(st, StatusCode::OK);
    let (st, body) = json_call(
        &app,
        "DELETE",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "stale delete not refused: {body}");
    assert_eq!(
        get(&app, "1").await["found"],
        json!(true),
        "the refused delete removed the document anyway"
    );
}

#[tokio::test]
async fn a_refused_delete_is_a_conflict_not_a_missing_document() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (_, _) = json_call(&app, "PUT", "/t/_doc/1", json!({"title": "moved", "n": 2})).await;
    let (_, body) = json_call(
        &app,
        "DELETE",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({}),
    )
    .await;
    // `not_found` here would be a lie about a document that is plainly
    // there, and it is the answer the unconditional path gives.
    assert_ne!(body["result"], json!("not_found"), "{body}");
    assert_eq!(
        body["error"]["type"], "version_conflict_engine_exception",
        "{body}"
    );
}

#[tokio::test]
async fn a_conditional_delete_that_matches_still_deletes() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, body) = json_call(
        &app,
        "DELETE",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=1"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["result"], json!("deleted"));
    assert_eq!(get(&app, "1").await["found"], json!(false));
}

// --- the bulk action line carries it as well ------------------------------

#[tokio::test]
async fn a_stale_bulk_line_fails_its_own_item_and_leaves_the_document() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (_, _) = json_call(&app, "PUT", "/t/_doc/1", json!({"title": "moved", "n": 2})).await;
    let line = format!(r#"{{"index":{{"_id":"1","if_seq_no":{seq},"if_primary_term":1}}}}"#);
    let (st, body) = ndjson(
        &app,
        "/t/_bulk",
        &[&line, r#"{"title":"bulk stale","n":77}"#],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "the batch itself is answered");
    assert_eq!(body["errors"], json!(true), "the item must fail: {body}");
    assert_eq!(
        body["items"][0]["index"]["error"]["type"], "version_conflict_engine_exception",
        "{body}"
    );
    assert_eq!(
        get(&app, "1").await["_source"]["title"],
        json!("moved"),
        "the stale bulk line overwrote the document"
    );
}

#[tokio::test]
async fn a_current_bulk_line_is_applied() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let line = format!(r#"{{"index":{{"_id":"1","if_seq_no":{seq},"if_primary_term":1}}}}"#);
    let (_, body) = ndjson(&app, "/t/_bulk", &[&line, r#"{"title":"bulk ok","n":8}"#]).await;
    assert_eq!(body["errors"], json!(false), "{body}");
    assert_eq!(get(&app, "1").await["_source"]["title"], json!("bulk ok"));
}

#[tokio::test]
async fn a_bulk_item_reports_the_sequence_number_it_wrote() {
    let app = seeded().await;
    let (_, body) = ndjson(
        &app,
        "/t/_bulk",
        &[r#"{"index":{"_id":"9"}}"#, r#"{"title":"nine","n":9}"#],
    )
    .await;
    assert!(
        body["items"][0]["index"]["_seq_no"].is_u64(),
        "a bulk item must carry _seq_no, or a client cannot chain a \
         conditional write after a bulk load: {body}"
    );
    assert_eq!(
        body["items"][0]["index"]["_primary_term"],
        json!(1),
        "{body}"
    );
}

// --- half-given and unsupported preconditions -----------------------------

#[tokio::test]
async fn one_half_of_the_pair_is_refused_rather_than_ignored() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_doc/1?if_seq_no=1",
        json!({"title": "half", "n": 1}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "a half-given precondition must not be dropped: {body}"
    );
}

#[tokio::test]
async fn a_primary_term_that_cannot_match_is_a_conflict() {
    let app = seeded().await;
    let seq = get(&app, "1").await["_seq_no"].as_u64().unwrap();
    let (st, body) = json_call(
        &app,
        "PUT",
        &format!("/t/_doc/1?if_seq_no={seq}&if_primary_term=7"),
        json!({"title": "wrong term", "n": 1}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(get(&app, "1").await["_source"]["title"], json!("first"));
}

#[tokio::test]
async fn external_versioning_is_refused_rather_than_ignored() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_doc/1?version=99&version_type=external",
        json!({"title": "externally versioned", "n": 1}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "external versioning decides which write wins; ignoring it makes \
         the last writer win instead: {body}"
    );
    assert_eq!(get(&app, "1").await["_source"]["title"], json!("first"));
}

#[tokio::test]
async fn create_and_a_sequence_number_together_are_refused() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_create/2?if_seq_no=1&if_primary_term=1",
        json!({"title": "two", "n": 2}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "`create` says absent and `if_seq_no` says at a version; both at \
         once is a mistake, not a stricter request: {body}"
    );
}

#[tokio::test]
async fn a_nonsense_refresh_value_is_refused() {
    let app = seeded().await;
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_doc/1?refresh=garbage",
        json!({"title": "x", "n": 1}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "refresh=garbage was accepted, so a typo in `wait_for` silently \
         stopped waiting: {body}"
    );
}

#[tokio::test]
async fn refresh_false_does_not_mean_refresh() {
    let app = seeded().await;
    // The old test was `params.refresh.is_some()`, which is true for
    // `?refresh=false`. This asks only that the write is accepted and
    // answered; the bug it guards is that `false` took the commit path.
    let (st, body) = json_call(
        &app,
        "PUT",
        "/t/_doc/3?refresh=false",
        json!({"title": "three", "n": 3}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], json!("created"));
}

/// Deleting a document and making it again started its numbers over, so a
/// writer that had read the first one overwrote the second.
async fn a_writer_from_before_the_delete_is_refused(
    app: &Router,
    restarted: impl AsyncFnOnce() -> Option<Router>,
) {
    let (_, read) = json_call(app, "GET", "/t/_doc/1", json!({})).await;
    let stale = read["_seq_no"].as_u64().expect("a number");
    let (st, gone) = json_call(app, "DELETE", "/t/_doc/1", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{gone}");
    let (st, made) = json_call(app, "PUT", "/t/_doc/1", json!({"n": 2})).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    // What a client is shown still counts the revisions of this document.
    assert_eq!(made["_version"], json!(1), "{made}");
    assert!(made["_seq_no"].as_u64() > gone["_seq_no"].as_u64());

    let replayed = restarted().await;
    let app = replayed.as_ref().unwrap_or(app);
    let guard = format!("if_seq_no={stale}&if_primary_term=1");
    for (method, uri, body) in [
        ("PUT", format!("/t/_doc/1?{guard}"), json!({"n": 99})),
        (
            "POST",
            format!("/t/_update/1?{guard}"),
            json!({"doc": {"n": 99}}),
        ),
        ("DELETE", format!("/t/_doc/1?{guard}"), json!({})),
    ] {
        let (st, body) = json_call(app, method, &uri, body).await;
        assert_eq!(st, StatusCode::CONFLICT, "{method} {uri}: {body}");
    }
    let line =
        json!({"index": {"_index": "t", "_id": "1", "if_seq_no": stale, "if_primary_term": 1}});
    let (_, bulk) = ndjson(app, "/_bulk", &[&line.to_string(), r#"{"n": 99}"#]).await;
    assert_eq!(bulk["items"][0]["index"]["status"], 409, "{bulk}");

    // Every read gives the number that lets the next write through.
    let (_, read) = json_call(app, "GET", "/t/_doc/1", json!({})).await;
    assert_eq!(read["_source"]["n"], json!(2), "{read}");
    assert_eq!(read["_seq_no"], made["_seq_no"], "{read}");
    let (_, many) = json_call(app, "POST", "/t/_mget", json!({"ids": ["1"]})).await;
    assert_eq!(many["docs"][0]["_seq_no"], made["_seq_no"], "{many}");
    let uri = format!("/t/_doc/1?if_seq_no={}&if_primary_term=1", made["_seq_no"]);
    let (st, body) = json_call(app, "PUT", &uri, json!({"n": 3})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["_version"], json!(2), "{body}");
}

#[tokio::test]
async fn a_document_made_again_is_not_the_one_that_was_read() {
    a_writer_from_before_the_delete_is_refused(&seeded().await, async || None).await;
}

/// The same after a restart, with every document held and with few enough that
/// the index has to answer for the rest.
#[tokio::test]
async fn nor_is_it_after_a_restart() {
    for doc_cache_entries in [None, Some(1)] {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let opts = EngineOptions {
                data_dir: dir.path().to_path_buf(),
                snapshot_interval: None,
                doc_cache_entries,
                ..Default::default()
            };
            Arc::new(TantivyEngine::open(opts).expect("open"))
        };
        let engine = open();
        let app = router(AppState::new(engine.clone()));
        let mapping = json!({"mappings": {"properties": {"n": {"type": "long"}}}});
        let (st, body) = json_call(&app, "PUT", "/t", mapping).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let (st, body) = json_call(&app, "PUT", "/t/_doc/1", json!({"n": 1})).await;
        assert_eq!(st, StatusCode::CREATED, "{body}");
        a_writer_from_before_the_delete_is_refused(&app, async || {
            // Others, so that the one asked about leaves a small cache.
            for i in 2..200 {
                let uri = format!("/t/_doc/{i}?refresh={}", i == 199);
                json_call(&app, "PUT", &uri, json!({"n": i})).await;
            }
            engine.shutdown();
            Some(router(AppState::new(open())))
        })
        .await;
    }
}
