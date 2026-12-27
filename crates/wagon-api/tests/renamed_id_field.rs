//! An index may call its id field something other than `id`.
//!
//! The Elasticsearch-compatible routes always honoured that. The native ones
//! parsed straight into the log's document type, which insists on `id`, so the
//! body the schema describes was a 400.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, EngineOptions, TantivyEngine};

async fn call(app: &axum::Router, method: &str, uri: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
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

async fn products(dir: &std::path::Path) -> axum::Router {
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open");
    let app = router(AppState::new(Arc::new(engine)));
    let schema = json!({
        "name": "products", "id_field": "sku",
        "fields": [{ "name": "sku", "type": "keyword" }, { "name": "title", "type": "text" }],
    });
    let (status, body) = call(&app, "PUT", "/v1/indices/products", schema.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    app
}

const DOC: &str = "/v1/indices/products/_doc";

#[tokio::test]
async fn a_document_is_written_under_the_id_field_its_schema_names() {
    let dir = tempfile::tempdir().unwrap();
    let app = products(dir.path()).await;
    let doc = json!({ "sku": "s1", "title": "red shoe" });
    let (status, body) = call(&app, "POST", DOC, doc.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["id"], "s1");

    // The spelling existing clients use.
    let doc = json!({ "id": "s2", "title": "blue shoe" });
    let (status, body) = call(&app, "POST", DOC, doc.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Both, disagreeing, is still refused.
    let doc = json!({ "id": "s3", "sku": "s4" });
    let (status, _) = call(&app, "POST", DOC, doc.to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn bulk_and_upsert_accept_it_too() {
    let dir = tempfile::tempdir().unwrap();
    let app = products(dir.path()).await;
    let lines = [
        json!({ "op": "index", "doc": { "sku": "s1", "title": "a" } }),
        json!({ "op": "update", "id": "s2", "ops": [], "upsert": { "sku": "s2", "title": "b" } }),
        json!({ "op": "index", "doc": { "title": "nameless" } }),
    ]
    .map(|l| l.to_string())
    .join("\n");
    let (status, body) = call(&app, "POST", "/v1/indices/products/_bulk", lines).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["status"], 201, "{body}");
    assert_eq!(body["items"][1]["status"], 201, "{body}");
    assert_eq!(body["items"][2]["status"], 400, "{body}");
    let message = body["items"][2]["error"]["message"].as_str().unwrap();
    assert!(message.contains("`sku`"), "names the field: {message}");

    let update = json!({ "id": "s5", "ops": [], "upsert": { "sku": "s5" } });
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/products/_update",
        update.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}
