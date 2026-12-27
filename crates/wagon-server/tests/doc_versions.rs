//! Compare-and-set over HTTP, against the real engine.
//!
//! `POST _doc?if_version=N` once appended two log events: a conditional
//! `DocPut` and then an unconditional `Index`. The `Index` rewrote the
//! document-store record, so the write reported a version one behind the one
//! it stored and burned two versions per write. A client that fed a write's
//! own reported version back as the next precondition got a 409 every time,
//! which is the whole point of the operation.
//!
//! Two events were also two chances to crash: a process that died between the
//! appends left a log whose replay produced a document-store record with no
//! matching index entry.
//!
//! One event now carries the precondition. These tests pin the three
//! properties that follow from that, and the fourth that reordering the
//! stores put at risk.

use serde_json::{json, Value};
use wagon_server::config::Config;

async fn send(method: reqwest::Method, url: String, body: Option<Value>) -> (u16, Value) {
    let mut req = reqwest::Client::new().request(method, url);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

fn doc(id: &str, title: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "body": "body text",
        "author_id": "a1",
        "language": "en",
        "created_at": 1_767_225_600_000i64,
        "tags": ["t"],
        "author_name": "Author One",
        "published": true,
    })
}

/// The shipped schema, so these tests exercise the same field types a user
/// meets first rather than a hand-rolled subset that could drift from it.
fn schema() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/wagon-server has two ancestors")
        .join("examples/posts-schema.json");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    serde_json::from_slice(&bytes).expect("posts-schema.json is valid JSON")
}

struct Server {
    base: String,
    _dir: tempfile::TempDir,
    _running: wagon_server::Running,
}

async fn start() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("server starts");
    let base = format!("http://{}", running.addr);
    let (status, body) = send(
        reqwest::Method::PUT,
        format!("{base}/v1/indices/posts"),
        Some(schema()),
    )
    .await;
    assert_eq!(status, 201, "index creation failed: {body}");
    Server {
        base,
        _dir: dir,
        _running: running,
    }
}

async fn write_cas(base: &str, id: &str, title: &str, if_version: u64) -> (u16, Value) {
    send(
        reqwest::Method::POST,
        format!("{base}/v1/indices/posts/_doc?if_version={if_version}&refresh=true"),
        Some(doc(id, title)),
    )
    .await
}

async fn read_doc(base: &str, id: &str) -> Value {
    let (status, body) = read_doc_raw(base, id).await;
    assert_eq!(status, 200, "reading {id} failed: {body}");
    body
}

/// A missing document answers 404 with the error envelope, not `found: false`.
async fn read_doc_raw(base: &str, id: &str) -> (u16, Value) {
    send(
        reqwest::Method::GET,
        format!("{base}/v1/indices/posts/_doc/{id}"),
        None,
    )
    .await
}

#[tokio::test]
async fn a_conditional_write_reports_the_version_it_stored() {
    let s = start().await;
    let (status, ack) = write_cas(&s.base, "d1", "v1", 0).await;
    assert_eq!(status, 201, "conditional create failed: {ack}");
    assert_eq!(ack["result"], "created");

    let stored = read_doc(&s.base, "d1").await;
    assert_eq!(
        ack["version"], stored["version"],
        "the write reported version {} but the record is at {}",
        ack["version"], stored["version"]
    );
    assert_eq!(ack["version"], 1, "a created record starts at version 1");
}

#[tokio::test]
async fn a_cas_loop_can_feed_its_own_reported_version_back() {
    let s = start().await;
    let (_, created) = write_cas(&s.base, "d2", "v1", 0).await;
    let mut version = created["version"].as_u64().expect("a version");

    // Three writes in a row, each using only what the previous one returned.
    // This is the loop the bug broke: no re-read in between.
    for round in 2..=4 {
        let (status, ack) = write_cas(&s.base, "d2", &format!("v{round}"), version).await;
        assert_eq!(
            status, 200,
            "round {round} was refused with its own reported version: {ack}"
        );
        version = ack["version"].as_u64().expect("a version");
        assert_eq!(version, round, "one write should bump the version by one");
    }

    let stored = read_doc(&s.base, "d2").await;
    assert_eq!(stored["version"], 4);
    assert_eq!(stored["source"]["title"], "v4");
}

#[tokio::test]
async fn a_stale_precondition_is_refused_and_changes_nothing() {
    let s = start().await;
    write_cas(&s.base, "d3", "v1", 0).await;
    let (_, second) = write_cas(&s.base, "d3", "v2", 1).await;
    assert_eq!(second["version"], 2);

    // Version 1 is now stale.
    let (status, err) = write_cas(&s.base, "d3", "clobber", 1).await;
    assert_eq!(status, 409, "a stale precondition must conflict: {err}");

    let stored = read_doc(&s.base, "d3").await;
    assert_eq!(stored["version"], 2, "the refused write bumped the version");
    assert_eq!(
        stored["source"]["title"], "v2",
        "the refused write changed the document"
    );
}

#[tokio::test]
async fn a_document_the_schema_rejects_leaves_no_record_behind() {
    let s = start().await;
    let mut bad = doc("ghost", "x");
    bad["created_at"] = json!("not-a-timestamp");

    let (status, err) = send(
        reqwest::Method::POST,
        format!("{}/v1/indices/posts/_doc?if_version=0&refresh=true", s.base),
        Some(bad),
    )
    .await;
    assert_eq!(status, 400, "an invalid date should be refused: {err}");

    // The document store is written before the index, so that a refused
    // compare-and-set leaves the index untouched. Validation therefore has to
    // happen before either store is touched, or a schema error would strand a
    // record for a document that was never indexed.
    let (status, stored) = read_doc_raw(&s.base, "ghost").await;
    assert_eq!(
        status, 404,
        "a rejected document left a document-store record: {stored}"
    );
}

#[tokio::test]
async fn an_unconditional_write_still_starts_at_version_one() {
    let s = start().await;
    let (status, ack) = send(
        reqwest::Method::POST,
        format!("{}/v1/indices/posts/_doc?refresh=true", s.base),
        Some(doc("d4", "v1")),
    )
    .await;
    assert_eq!(status, 201, "plain index failed: {ack}");
    assert_eq!(ack["version"], 1);
    assert_eq!(read_doc(&s.base, "d4").await["version"], 1);
}
