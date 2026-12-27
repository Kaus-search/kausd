//! Scrolls: walking a whole result set while the index underneath keeps moving.
//!
//! The point of a scroll, as against Wagon's plain cursor, is that it holds the
//! reader it started with. A cursor refuses to resume once the index has
//! committed, because it cannot promise not to skip or repeat a document; a
//! scroll can keep going, and sees the index as it was when it began. The test
//! that matters here is the one that writes and commits in the middle of a walk.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, SearchRequest, Value, WriteOp};

fn keyword(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Keyword { lowercase: false },
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

struct Fixture {
    engine: TantivyEngine,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(EngineOptions {
            data_dir: dir.path().to_path_buf(),
            snapshot_interval: None,
            ..Default::default()
        })
        .expect("open engine");
        engine
            .create_index(IndexSchema {
                streaming: None,
                analyzers: Vec::new(),
                name: "t".into(),
                id_field: "id".into(),
                fields: vec![keyword("id"), keyword("grp")],
                counters: Vec::new(),
                commit_interval_ms: 10,
                shards: 1,
                routing_field: None,
                shard_nodes: None,
                placement_version: 0,
            })
            .expect("create index");
        Fixture { engine, _dir: dir }
    }

    fn write(&self, id: &str) {
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str(id.to_string()));
        fields.insert("grp".to_string(), Value::Str("all".to_string()));
        self.engine
            .apply(
                "t",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
    }

    fn req(&self, size: usize) -> SearchRequest {
        serde_json::from_value(serde_json::json!({
            "index": "t",
            "size": size,
            // `desc`, not `order`. This test sent the Elasticsearch
            // spelling for as long as it existed; the key was dropped and
            // the sort fell back to its default, which happened to be the
            // same ascending order, so nothing ever failed.
            "sort": [{"field": "id", "desc": false}],
        }))
        .expect("request")
    }

    /// Walk a scroll to the end, returning every id it handed back.
    fn walk(&self, size: usize) -> Vec<String> {
        let (first, id) = self
            .engine
            .scroll_start(&self.req(size), 60_000, None)
            .expect("scroll_start");
        let mut seen: Vec<String> = first.hits.iter().map(|h| h.id.to_string()).collect();
        loop {
            let (page, _) = self
                .engine
                .scroll_next(&id, 60_000, None)
                .expect("scroll_next");
            if page.hits.is_empty() {
                break;
            }
            seen.extend(page.hits.iter().map(|h| h.id.to_string()));
        }
        self.engine.scroll_clear(&id).expect("clear");
        seen
    }
}

fn ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("d{i:03}")).collect()
}

#[test]
fn a_scroll_walks_every_document_once() {
    let f = Fixture::new();
    for id in ids(25) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");

    let seen = f.walk(10);
    assert_eq!(seen, ids(25), "a scroll must hand back every document once");
}

#[test]
fn a_scroll_whose_pages_divide_evenly_still_ends() {
    // 20 documents in pages of 10: the last full page is followed by an empty
    // one. A walk that stopped only on a short page would never finish here.
    let f = Fixture::new();
    for id in ids(20) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");

    assert_eq!(f.walk(10), ids(20));
}

#[test]
fn a_scroll_keeps_seeing_the_index_it_started_with() {
    let f = Fixture::new();
    for id in ids(20) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");

    let (first, scroll) = f
        .engine
        .scroll_start(&f.req(5), 60_000, None)
        .expect("scroll_start");
    assert_eq!(first.hits.len(), 5);

    // The index moves underneath the walk: twenty more documents, committed.
    for i in 100..120 {
        f.write(&format!("d{i:03}"));
    }
    f.engine.refresh("t").expect("refresh");

    let mut seen: Vec<String> = first.hits.iter().map(|h| h.id.to_string()).collect();
    loop {
        let (page, _) = f
            .engine
            .scroll_next(&scroll, 60_000, None)
            .expect("a scroll must survive a commit; that is what it is for");
        if page.hits.is_empty() {
            break;
        }
        seen.extend(page.hits.iter().map(|h| h.id.to_string()));
    }

    assert_eq!(
        seen,
        ids(20),
        "the walk must see the twenty documents that existed when it began, \
         and none of the twenty added during it"
    );
}

#[test]
fn a_plain_cursor_refuses_after_a_commit() {
    // The contrast that makes the test above worth having: without a held
    // reader, resuming is refused rather than risking a skipped or repeated
    // document. If this ever starts passing, scrolls are no longer the only
    // way to walk a moving index and the comment above is stale.
    let f = Fixture::new();
    for id in ids(20) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");

    let mut req = f.req(5);
    req.cursor = Some(String::new());
    let first = f.engine.search(&req, None).expect("first page");
    let cursor = first.cursor.expect("a cursor for the next page");

    f.write("d900");
    f.engine.refresh("t").expect("refresh");

    req.cursor = Some(cursor);
    let err = f
        .engine
        .search(&req, None)
        .expect_err("a cursor must refuse to resume across a commit");
    assert!(
        err.to_string().contains("point in time"),
        "unexpected refusal: {err}"
    );
}

#[test]
fn an_exhausted_scroll_keeps_answering_with_no_hits() {
    let f = Fixture::new();
    for id in ids(3) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");

    let (_, scroll) = f
        .engine
        .scroll_start(&f.req(10), 60_000, None)
        .expect("scroll_start");
    for _ in 0..3 {
        let (page, _) = f
            .engine
            .scroll_next(&scroll, 60_000, None)
            .expect("an exhausted scroll answers rather than erroring");
        assert!(page.hits.is_empty());
        assert_eq!(
            page.total, 3,
            "the total stays the one the walk started with"
        );
    }
}

#[test]
fn a_cleared_scroll_is_gone() {
    let f = Fixture::new();
    f.write("d000");
    f.engine.refresh("t").expect("refresh");

    let (_, scroll) = f
        .engine
        .scroll_start(&f.req(1), 60_000, None)
        .expect("scroll_start");
    assert!(f.engine.scroll_clear(&scroll).expect("clear"));
    assert!(
        !f.engine.scroll_clear(&scroll).expect("second clear"),
        "clearing twice must report that there was nothing left to clear"
    );
    f.engine
        .scroll_next(&scroll, 60_000, None)
        .expect_err("a cleared scroll must not answer");
}

#[test]
fn an_unknown_scroll_is_refused() {
    let f = Fixture::new();
    let err = f
        .engine
        .scroll_next("nosuchscroll", 60_000, None)
        .expect_err("an unknown scroll must be refused");
    assert!(err.to_string().contains("no scroll"), "{err}");
}

#[test]
fn clearing_them_all_reports_how_many_went() {
    let f = Fixture::new();
    f.write("d000");
    f.engine.refresh("t").expect("refresh");
    for _ in 0..3 {
        f.engine
            .scroll_start(&f.req(1), 60_000, None)
            .expect("scroll_start");
    }
    assert_eq!(f.engine.scroll_clear_all().expect("clear all"), 3);
    assert_eq!(f.engine.scroll_clear_all().expect("again"), 0);
}

// ------------------------------------------------- the OpenSearch surface ---
//
// What an OpenSearch client actually calls: `_search?scroll=1m` to open a walk,
// `POST /_search/scroll` with the `_scroll_id` to continue it, and
// `DELETE /_search/scroll` to let it go.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use std::sync::Arc;
use tower::ServiceExt;

fn router_over(engine: TantivyEngine) -> Router {
    wagon_api::api_router(wagon_api::AppState::new(Arc::new(engine)))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        })
        .expect("request");
    let res = app.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn an_opensearch_client_can_scroll_over_http() {
    let f = Fixture::new();
    for id in ids(25) {
        f.write(&id);
    }
    f.engine.refresh("t").expect("refresh");
    let app = router_over(f.engine);

    let (status, body) = call(
        &app,
        "POST",
        "/t/_search?scroll=1m",
        Some(serde_json::json!({
            "size": 10,
            "sort": [{"id": "asc"}],
            "query": {"match_all": {}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let scroll_id = body["_scroll_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a scroll must come back with a _scroll_id: {body}"))
        .to_string();
    let mut seen = body["hits"]["hits"].as_array().expect("hits").len();
    assert_eq!(seen, 10);

    // Continue until a page comes back empty, which is how a client knows.
    loop {
        let (status, body) = call(
            &app,
            "POST",
            "/_search/scroll",
            Some(serde_json::json!({ "scroll_id": scroll_id, "scroll": "1m" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let n = body["hits"]["hits"].as_array().expect("hits").len();
        if n == 0 {
            break;
        }
        seen += n;
    }
    assert_eq!(seen, 25, "the walk must cover every document");

    let (status, body) = call(
        &app,
        "DELETE",
        "/_search/scroll",
        Some(serde_json::json!({ "scroll_id": [scroll_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["num_freed"], 1, "{body}");
}

#[tokio::test]
async fn a_search_without_scroll_carries_no_scroll_id() {
    // A plain search must not start a walk, or every ordinary query would pin
    // a reader until it expired.
    let f = Fixture::new();
    f.write("d000");
    f.engine.refresh("t").expect("refresh");
    let app = router_over(f.engine);

    let (status, body) = call(
        &app,
        "POST",
        "/t/_search",
        Some(serde_json::json!({"query": {"match_all": {}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("_scroll_id").is_none(), "{body}");
}

#[tokio::test]
async fn clearing_all_scrolls_over_http() {
    let f = Fixture::new();
    f.write("d000");
    f.engine.refresh("t").expect("refresh");
    let app = router_over(f.engine);

    for _ in 0..2 {
        let (status, _) = call(
            &app,
            "POST",
            "/t/_search?scroll=1m",
            Some(serde_json::json!({"size": 1, "query": {"match_all": {}}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, body) = call(
        &app,
        "DELETE",
        "/_search/scroll",
        Some(serde_json::json!({ "scroll_id": "_all" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["num_freed"], 2, "{body}");
}
