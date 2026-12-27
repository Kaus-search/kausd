//! Boot a real server on an ephemeral port, write, search, shut down cleanly —
//! and then prove the data came back after a restart, which is what the
//! snapshot-then-replay ordering exists for.

use serde_json::{json, Value};
use wagon_server::config::Config;

async fn get(base: &str, path: &str) -> (u16, Value) {
    let res = reqwest::get(format!("{base}{path}")).await.unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn post(base: &str, path: &str, body: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn put(base: &str, path: &str, body: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .put(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

fn schema() -> Value {
    json!({
        "fields": [
            // The id field is declared like any other: `wagon-schema` rejects a
            // schema whose `id_field` is not in `fields`.
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"},
            {"name": "lang", "type": "keyword", "fast": true}
        ],
        "counters": [{"name": "likes", "type": "i64", "default": 0.0}]
    })
}

#[tokio::test]
async fn boots_indexes_searches_and_shuts_down() {
    let dir = tempfile::tempdir().unwrap();
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("server starts");
    let base = format!("http://{}", running.addr);

    // Recovery ran before the socket opened, so readiness is green already.
    let (status, body) = get(&base, "/readyz").await;
    assert_eq!(status, 200);
    assert_eq!(body["ready"], true);

    let (status, _) = get(&base, "/healthz").await;
    assert_eq!(status, 200);

    let (status, _) = put(&base, "/v1/indices/posts", schema()).await;
    assert_eq!(status, 201);

    let (status, body) = post(
        &base,
        "/v1/indices/posts/_doc?refresh=true",
        json!({"id": "p1", "title": "hello world", "lang": "en"}),
    )
    .await;
    assert_eq!(status, 201, "{body}");

    let (status, body) = post(
        &base,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match", "field": "title", "text": "world"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["hits"][0]["id"], "p1");

    // Counters are visible without a commit.
    let (status, _) = post(
        &base,
        "/v1/indices/posts/_counters",
        json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 7}]}),
    )
    .await;
    // 201: nothing has counted p1 before, so this write creates the counter
    // row. A second bump of the same id answers 200. The distinction is
    // tested properly in `api_corrections.rs`; this test only needs the
    // write to succeed.
    assert_eq!(status, 201);
    // Counters are not fields, so they are read through an expression rather
    // than named as a sort key: `sort` keys must be declared `fast` fields.
    let (status, body) = post(
        &base,
        "/v1/indices/posts/_search",
        json!({
            "query": {"type": "match_all"},
            "sort": [{"field": "_expr", "expr": "counter(\"likes\")", "desc": true}]
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["hits"][0]["sort_values"][0], 7.0, "{body}");

    // Metrics saw the traffic.
    let text = reqwest::get(format!("{base}/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains("wagon_http_requests_total"),
        "metrics should carry request counters, got:\n{text}"
    );

    running.shutdown().await.expect("clean shutdown");

    // The port is closed once shutdown returns.
    assert!(
        reqwest::get(format!("{base}/healthz")).await.is_err(),
        "listener should be closed after shutdown"
    );

    // Restart: the shutdown snapshot plus the WAL bring everything back.
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("server restarts");
    let base = format!("http://{}", running.addr);

    let (status, body) = post(&base, "/v1/indices/posts/_count", json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 1, "the document survived the restart");

    let (status, body) = get(&base, "/v1/indices/posts/_doc/p1").await;
    assert_eq!(status, 200);
    assert_eq!(body["source"]["title"], "hello world");

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn seed_corpus_is_searchable_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed.json");
    std::fs::write(
        &seed_path,
        serde_json::to_vec(&json!({
            "indices": [{
                "name": "demo",
                "fields": [
                    {"name": "id", "type": "keyword", "fast": true},
                    {"name": "title", "type": "text"}
                ],
                "counters": [{"name": "likes", "type": "i64"}]
            }],
            "documents": {"demo": [{"id": "d1", "title": "wagon demo"}]},
            "counters": {"demo": [{"id": "d1", "ops": [{"kind": "incr", "name": "likes", "by": 1}]}]}
        }))
        .unwrap(),
    )
    .unwrap();

    let mut cfg = Config::for_test(dir.path().join("data"));
    cfg.seed = Some(seed_path);
    let running = wagon_server::start(cfg).await.unwrap();
    let base = format!("http://{}", running.addr);

    let (status, body) = post(
        &base,
        "/v1/indices/demo/_search",
        json!({"query": {"type": "match", "field": "title", "text": "demo"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 1);

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn named_queries_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = format!("http://{}", running.addr);

    put(&base, "/v1/indices/posts", schema()).await;
    post(
        &base,
        "/v1/indices/posts/_doc?refresh=true",
        json!({"id": "p1", "title": "hello world", "lang": "en"}),
    )
    .await;
    let (status, _) = put(
        &base,
        "/v1/q/feed",
        json!({
            "index": "posts",
            "defaults": {"lang": "en", "size": 10},
            "template": {
                "query": {
                    "type": "bool",
                    "must": [{"type": "phrase_prefix", "field": "title", "text": "{{q}}"}],
                    "filter": [{"type": "term", "field": "lang", "value": "{{lang}}"}]
                },
                "size": "{{size}}"
            }
        }),
    )
    .await;
    assert_eq!(status, 201);
    running.shutdown().await.unwrap();

    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = format!("http://{}", running.addr);
    let (status, body) = get(&base, "/v1/q/feed?q=hello%20wor").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["hits"][0]["id"], "p1");

    running.shutdown().await.unwrap();
}

/// A client that had sent half a request kept the server from ever stopping, so
/// that it was killed without its last commit and snapshot.
#[tokio::test]
async fn half_a_request_does_not_hold_up_a_shutdown() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let mut running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("server starts");
    running.close_within = std::time::Duration::from_secs(1);
    let mut half = tokio::net::TcpStream::connect(running.addr).await.unwrap();
    let head = "PUT /posts/_doc/1 HTTP/1.1\r\nhost: x\r\ncontent-length: 1000\r\n\r\n{";
    half.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tokio::time::timeout(std::time::Duration::from_secs(15), running.shutdown())
        .await
        .expect("the shutdown waits for the other half")
        .expect("a clean stop");
    drop(half);
}
