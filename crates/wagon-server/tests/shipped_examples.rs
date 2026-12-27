//! The shipped artefacts, exercised by `cargo test --all`.
//!
//! `scripts/verify.sh` covers all of this against a real `wagond` process, but
//! it is not what runs on every commit. These three tests pin the parts that
//! would otherwise only break in the end-to-end suite:
//!
//! 1. the files in `examples/` still load and still answer the way the README
//!    says (the home feed regressed to one hit once — hence the explicit 60);
//! 2. `--seed` works on the bare-array shape that `examples/demo-corpus.json`
//!    is, not only on the object shape that `deploy/seed/demo.json` is;
//! 3. every path in `crates/wagon-api/openapi.yaml` is actually routed, so the
//!    published contract cannot drift away from the server by deletion.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use wagon_server::config::Config;

/// The repository root, from this crate's manifest directory.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/wagon-server has two ancestors")
        .to_path_buf()
}

fn example(name: &str) -> PathBuf {
    repo_root().join("examples").join(name)
}

fn read_json(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{} is not valid JSON: {e}", path.display()))
}

async fn send(method: reqwest::Method, url: String, body: Option<Value>) -> (u16, Value) {
    let mut req = reqwest::Client::new().request(method, url);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn post(base: &str, path: &str, body: Value) -> (u16, Value) {
    send(reqwest::Method::POST, format!("{base}{path}"), Some(body)).await
}

async fn put(base: &str, path: &str, body: Value) -> (u16, Value) {
    send(reqwest::Method::PUT, format!("{base}{path}"), Some(body)).await
}

async fn get(base: &str, path: &str) -> (u16, Value) {
    send(reqwest::Method::GET, format!("{base}{path}"), None).await
}

/// `examples/home-feed-query.json` is a `NamedQuery`: the search request is
/// under `template`. An earlier revision called it `request`; accept either so
/// this test pins behaviour rather than a key name.
fn feed_request(feed: &Value) -> Value {
    feed.get("template")
        .or_else(|| feed.get("request"))
        .cloned()
        .expect("home-feed-query.json has a `template` (or legacy `request`)")
}

/// Load the demo corpus through `_bulk`, exactly as the README's quick start
/// does, and check the queries the README promises.
#[tokio::test]
async fn shipped_examples_still_work() {
    let dir = tempfile::tempdir().unwrap();
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("server starts");
    let base = format!("http://{}", running.addr);

    let schema = read_json(&example("posts-schema.json"));
    let (status, _) = put(&base, "/v1/indices/posts", schema).await;
    assert_eq!(status, 201, "examples/posts-schema.json must be accepted");

    let corpus = read_json(&example("demo-corpus.json"));
    let docs = corpus.as_array().expect("demo-corpus.json is an array");
    assert_eq!(docs.len(), 60, "the demo corpus is 60 documents");

    let ndjson: String = docs
        .iter()
        .map(|doc| serde_json::to_string(&json!({"op": "index", "doc": doc})).unwrap() + "\n")
        .collect();
    let res = reqwest::Client::new()
        .post(format!("{base}/v1/indices/posts/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(ndjson)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let bulk: Value = res.json().await.unwrap();
    assert_eq!(bulk["errors"], false, "bulk load reported errors: {bulk}");
    assert_eq!(bulk["items"].as_array().unwrap().len(), 60);

    let (status, count) = post(&base, "/v1/indices/posts/_count", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(count["count"], 60);

    // The regression this test exists for: the shipped feed once returned a
    // single hit. It matches the whole corpus and collapses to one per author.
    let feed = read_json(&example("home-feed-query.json"));
    let mut request = feed_request(&feed);
    if let Some(defaults) = feed.get("defaults").and_then(Value::as_object) {
        let params = request
            .as_object_mut()
            .unwrap()
            .entry("params")
            .or_insert_with(|| json!({}));
        for (k, v) in defaults {
            params[k] = v.clone();
        }
    }
    let (status, body) = post(&base, "/v1/indices/posts/_search", request.clone()).await;
    assert_eq!(status, 200, "the shipped feed query must run: {body}");
    assert_eq!(
        body["total"], 60,
        "the shipped feed must match the whole corpus, not a subset: {body}"
    );
    let hits = body["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 6, "one hit per author, and there are 6 authors");
    for hit in hits {
        assert_eq!(
            hit["inner_hits"].as_array().map(Vec::len),
            Some(2),
            "collapse asked for 2 inner hits"
        );
    }

    // It also has to work the way callers actually use it: registered server-side.
    let (status, _) = put(
        &base,
        "/v1/q/home_feed",
        json!({
            "index": feed.get("index").cloned().unwrap_or(json!("posts")),
            "defaults": feed.get("defaults").cloned().unwrap_or(json!({})),
            "template": feed_request(&feed),
        }),
    )
    .await;
    assert_eq!(status, 201);
    let (status, body) = get(&base, "/v1/q/home_feed").await;
    assert_eq!(status, 200);
    assert_eq!(body["total"], 60, "registered feed: {body}");

    // Indic tokenisation, on text taken from the corpus. A tokeniser that
    // splits on "not a letter" fractures these at the vowel signs.
    for (text, expected) in [
        ("శోధన యంత్రం", vec!["శోధన", "యంత్రం"]),
        ("ಹುಡುಕಾಟ ಎಂಜಿನ್", vec!["ಹುಡುಕಾಟ", "ಎಂಜಿನ್"]),
        ("नया संस्करण", vec!["नया", "संस्करण"]),
    ] {
        let (status, body) = post(
            &base,
            "/v1/indices/posts/_analyze",
            json!({"text": text, "field": "body"}),
        )
        .await;
        assert_eq!(status, 200);
        let tokens: Vec<&str> = body["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["token"].as_str().unwrap())
            .collect();
        assert_eq!(tokens, expected, "tokenising {text:?}");
    }

    // The engine's reason to exist: a counter bump changes the score with no
    // reindex and no commit.
    let scoring = json!({
        "query": {
            "type": "script_score",
            "query": {"type": "term", "field": "id", "value": "p1"},
            "expr": "saturation(counter(\"likes\"), 50.0) * 1000.0",
            "mode": "replace"
        },
        "size": 1
    });
    let (_, before) = post(&base, "/v1/indices/posts/_search", scoring.clone()).await;
    let before_score = before["hits"][0]["score"].as_f64().unwrap();
    let (status, _) = post(
        &base,
        "/v1/indices/posts/_counters",
        json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 50}]}),
    )
    .await;
    // 200 or 201: a counter write says `created` the first time a document
    // is counted. Which one it is here depends on whether the shipped
    // example has already counted `p1`, and this test is about the score
    // changing without a reindex, not about that distinction -- which has
    // its own tests in `wagon-api`.
    assert!(
        status == 200 || status == 201,
        "a counter write should have been accepted, got {status}"
    );
    let (_, after) = post(&base, "/v1/indices/posts/_search", scoring).await;
    let after_score = after["hits"][0]["score"].as_f64().unwrap();
    assert!(
        (before_score - 0.0).abs() < 1e-6 && (after_score - 500.0).abs() < 1e-3,
        "a counter bump must change the score without a reindex: {before_score} -> {after_score}"
    );

    running.shutdown().await.unwrap();
}

/// `--seed` has to cope with the bare-array shape, because that is what
/// `examples/demo-corpus.json` is and what the README points people at.
#[tokio::test]
async fn seeding_from_the_bare_array_example_works() {
    let dir = tempfile::tempdir().unwrap();

    // Declare the index first, in its own process, so the seed loads into it.
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = format!("http://{}", running.addr);
    let (status, _) = put(
        &base,
        "/v1/indices/posts",
        read_json(&example("posts-schema.json")),
    )
    .await;
    assert_eq!(status, 201);
    running.shutdown().await.unwrap();

    let mut cfg = Config::for_test(dir.path().to_path_buf());
    cfg.seed = Some(example("demo-corpus.json"));
    cfg.seed_index = Some("posts".to_string());
    let running = wagon_server::start(cfg)
        .await
        .expect("seeded server starts");
    let base = format!("http://{}", running.addr);

    let (status, _) = post(&base, "/v1/indices/posts/_refresh", json!({})).await;
    assert_eq!(status, 200);
    let (status, count) = post(&base, "/v1/indices/posts/_count", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(
        count["count"], 60,
        "--seed on a bare array must load every document"
    );

    running.shutdown().await.unwrap();
}

/// Every path in the published OpenAPI document must be routed.
///
/// The server answers an unrouted path with `{"error":{"type":"not_found",
/// "message":"no such route"}}`, which is distinguishable from the 404 a routed
/// path gives for a missing index or document. So: for each documented path, at
/// least one HTTP method must get past the router.
///
/// This catches a route being deleted or renamed out from under the document.
/// It cannot catch the other direction — axum does not expose its route table,
/// so a route that exists and is *not* documented goes unnoticed here.
#[tokio::test]
async fn every_documented_path_is_routed() {
    let openapi = repo_root().join("crates/wagon-api/openapi.yaml");
    let text = std::fs::read_to_string(&openapi)
        .unwrap_or_else(|e| panic!("reading {}: {e}", openapi.display()));

    // Hand-rolled rather than pulling in a YAML parser for one section: the
    // `paths:` block is a flat map of two-space-indented keys starting with a
    // slash. If the document's shape changes, the assertion below fires.
    let mut paths = Vec::new();
    let mut in_paths = false;
    for line in text.lines() {
        if line.trim_end() == "paths:" {
            in_paths = true;
            continue;
        }
        if !in_paths {
            continue;
        }
        if !line.starts_with(' ') && !line.trim().is_empty() {
            break; // a new top-level key: the paths block is over
        }
        if let Some(rest) = line.strip_prefix("  /") {
            if let Some(name) = rest.strip_suffix(':') {
                paths.push(format!("/{name}"));
            }
        }
    }
    assert!(
        paths.len() >= 15,
        "only found {} paths in openapi.yaml — has the document's shape changed?",
        paths.len()
    );

    let dir = tempfile::tempdir().unwrap();
    let running = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = format!("http://{}", running.addr);

    let (status, _) = put(
        &base,
        "/v1/indices/posts",
        read_json(&example("posts-schema.json")),
    )
    .await;
    assert_eq!(status, 201);

    let mut unrouted = Vec::new();
    for documented in &paths {
        let concrete = documented
            .replace("{index}", "posts")
            .replace("{id}", "p1")
            .replace("{name}", "some_template");

        let mut routed = false;
        for method in [
            reqwest::Method::GET,
            reqwest::Method::POST,
            reqwest::Method::PUT,
            reqwest::Method::DELETE,
        ] {
            let (status, body) = send(method, format!("{base}{concrete}"), Some(json!({}))).await;
            let is_unrouted = status == 404 && body["error"]["message"] == "no such route";
            if !is_unrouted {
                routed = true;
                break;
            }
        }
        if !routed {
            unrouted.push(documented.clone());
        }
    }

    assert!(
        unrouted.is_empty(),
        "openapi.yaml documents paths the server does not route: {unrouted:?}"
    );

    running.shutdown().await.unwrap();
}
