//! `/readyz` says what the last *snapshot* covers.
//!
//! It used to answer with the writer's live position and the current time,
//! under the same field names. Both are plausible values for a snapshot's
//! offset and age, so nothing looked wrong: an index that had never been
//! snapshotted reported one taken a moment ago that covered everything.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::engine::Engine;
use wagon_api::{router, AppState, EngineOptions, TantivyEngine};

fn open(dir: &Path) -> Arc<TantivyEngine> {
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open");
    engine.set_ready(true);
    Arc::new(engine)
}

async fn call(engine: &Arc<TantivyEngine>, method: &str, uri: &str, body: Value) -> Value {
    let app = router(AppState::new(engine.clone() as Arc<dyn Engine>));
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(
        status.is_success() && status != StatusCode::NO_CONTENT,
        "{method} {uri}: {status} {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn checkpoint(engine: &Arc<TantivyEngine>) -> Value {
    call(engine, "GET", "/readyz", Value::Null).await["checkpoint"].clone()
}

async fn create(engine: &Arc<TantivyEngine>, index: &str) {
    let schema = json!({
        "name": index, "id_field": "id",
        "fields": [{ "name": "id", "type": "keyword" }],
    });
    call(engine, "PUT", &format!("/v1/indices/{index}"), schema).await;
}

async fn write(engine: &Arc<TantivyEngine>, index: &str, ids: &[&str]) {
    for id in ids {
        let uri = format!("/v1/indices/{index}/_doc");
        call(engine, "POST", &uri, json!({ "id": id })).await;
    }
}

#[tokio::test]
async fn an_index_never_snapshotted_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    create(&engine, "a").await;
    write(&engine, "a", &["1", "2", "3"]).await;

    assert_eq!(
        checkpoint(&engine).await,
        json!({ "offsets": {}, "taken_at": null, "replay": { "a": 3 } })
    );
}

#[tokio::test]
async fn the_checkpoint_stays_where_the_snapshot_was_taken() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    create(&engine, "a").await;
    write(&engine, "a", &["1", "2", "3"]).await;
    call(&engine, "POST", "/v1/_snapshot", Value::Null).await;

    let at_snapshot = checkpoint(&engine).await;
    assert_eq!(at_snapshot["offsets"], json!({ "a": 3 }));
    assert_eq!(at_snapshot["replay"], json!({ "a": 0 }));
    assert!(at_snapshot["taken_at"].is_i64());

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    write(&engine, "a", &["4", "5"]).await;
    let later = checkpoint(&engine).await;
    assert_eq!(later["offsets"], at_snapshot["offsets"]);
    assert_eq!(later["taken_at"], at_snapshot["taken_at"]);
    assert_eq!(later["replay"], json!({ "a": 2 }));

    // One index covered and one not: the uncovered one is not hidden behind
    // the covered one's date.
    create(&engine, "b").await;
    write(&engine, "b", &["1"]).await;
    let mixed = checkpoint(&engine).await;
    assert_eq!(mixed["offsets"], json!({ "a": 3 }));
    assert_eq!(mixed["replay"], json!({ "a": 2, "b": 1 }));

    // A restart restores that snapshot, so it still knows about it.
    drop(engine);
    let reopened = checkpoint(&open(dir.path())).await;
    assert_eq!(reopened["taken_at"], at_snapshot["taken_at"]);
    assert_eq!(reopened["offsets"], json!({ "a": 3 }));
}
