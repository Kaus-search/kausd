//! The six API corrections made before 1.0 froze the surface.
//!
//! Each came from writing a client against a running server and finding that
//! the server would not answer a question a client has to ask. They are
//! grouped here rather than spread through the other test files because the
//! thing they have in common -- an answer a client could not act on -- is
//! what each test is checking, and because 1.0 is the last chance to change
//! any of them.
//!
//! These run against `MemEngine`. Where a behaviour also has to hold on
//! `TantivyEngine` the test says so.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, MemEngine};

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let req = match body {
        Some(b) => req.body(Body::from(b.to_string())).unwrap(),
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
            {"name": "title", "type": "text"}
        ],
        "counters": [
            {"name": "likes", "type": "i64", "default": 0.0},
            {"name": "score", "type": "f64"},
            {"name": "viewers", "type": "i64_set"}
        ]
    })
}

async fn with_index() -> Router {
    let app = router(AppState::new(Arc::new(MemEngine::new())));
    let (status, body) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    app
}

// ------------------------------------------------- 1. reading a counter ---

/// Counters could be written and ranked on and never read. Verifying one
/// meant running a `script_score` search or reading an `_explain` tree, both
/// of which answer a different question.
#[tokio::test]
async fn a_counter_can_be_read_back_without_running_a_query() {
    let app = with_index().await;

    let (status, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(json!({"id": "p1", "ops": [
            {"kind": "incr", "name": "likes", "by": 7},
            {"kind": "add_to_set", "name": "viewers", "values": [4711, 4712]}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = call(&app, "GET", "/v1/indices/posts/_counters/p1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["index"], "posts");
    assert_eq!(body["id"], "p1");
    assert_eq!(body["found"], true);
    // Compared as a number rather than by JSON token: `MemEngine` keeps every
    // counter as an f64 and the real engine keeps an `i64` as an `i64`, so
    // `7` and `7.0` are the same answer from two engines.
    assert_eq!(body["counters"]["likes"].as_f64(), Some(7.0));
    assert_eq!(body["counters"]["viewers"], json!([4711, 4712]));
    // Declared and never written: the default, which is what the scoring
    // loop reads. A read that left it out would disagree with the ranking.
    assert_eq!(body["counters"]["score"], Value::Null);

    // A second bump is visible immediately: counters never wait for a commit.
    let (status, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 1}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = call(&app, "GET", "/v1/indices/posts/_counters/p1", None).await;
    assert_eq!(body["counters"]["likes"].as_f64(), Some(8.0));
}

/// A document nobody has counted is not a 404. The counter store cannot tell
/// "never counted" from "no such document", and answering 404 would assert
/// the second when only the first is known.
#[tokio::test]
async fn an_uncounted_document_reads_as_the_defaults_with_found_false() {
    let app = with_index().await;
    let (status, body) = call(&app, "GET", "/v1/indices/posts/_counters/ghost", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["found"], false);
    assert_eq!(
        body["counters"]["likes"].as_f64(),
        Some(0.0),
        "a declared counter must read as its default, because that is what a \
         query scoring this document would see"
    );
    assert_eq!(body["counters"]["viewers"], json!([]));
}

#[tokio::test]
async fn reading_counters_on_a_missing_index_is_404() {
    let app = router(AppState::new(Arc::new(MemEngine::new())));
    let (status, body) = call(&app, "GET", "/v1/indices/nope/_counters/p1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], "index_not_found");
}

/// Likes, views and viewer ids are the document, so reading them needs the
/// same grant reading the document needs -- not a weaker one, and not none.
#[test]
fn reading_counters_needs_the_same_privilege_as_reading_the_document() {
    use wagon_auth::policy::Action;
    use wagon_auth::request::{required, Required};

    assert_eq!(
        required("GET", "/v1/indices/posts/_counters/p1"),
        Some(Required::Action(Action::Read("posts".into())))
    );
    assert_eq!(
        required("GET", "/v1/indices/posts/_counters/p1"),
        required("GET", "/v1/indices/posts/_doc/p1"),
        "the counter read and the document read must ask for the same thing"
    );
    // Writing counters is still a write, and the read must not have widened it.
    assert_eq!(
        required("POST", "/v1/indices/posts/_counters"),
        Some(Required::Action(Action::Write("posts".into())))
    );
}

// ------------------------------------------- 2. the snapshot name means it ---

/// The repository routes read the registry out of the engine's data
/// directory, so these run on `TantivyEngine`: it is the engine with one, and
/// the one an operator will be talking to.
fn fs_repo_app() -> (Router, Vec<tempfile::TempDir>, std::path::PathBuf) {
    use wagon_api::{EngineOptions, TantivyEngine};

    let data = tempfile::tempdir().expect("tempdir");
    // Outside the data directory on purpose: Wagon refuses a repository inside
    // it, because a backup that dies with the thing it is backing up is not
    // a backup.
    let repo = tempfile::tempdir().expect("tempdir");
    let location = repo.path().join("repo");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: data.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    let app = router(AppState::new(Arc::new(engine)));
    (app, vec![data, repo], location)
}

/// Lay a backup down in an `fs` repository by hand. `MemEngine` cannot take
/// one, and what is under test is the read, not the write.
fn put_backup(location: &std::path::Path, index: &str, snapshot: &str) {
    let dir = location.join(index).join(snapshot);
    std::fs::create_dir_all(&dir).expect("make backup dir");
    // The checkpoint is what makes a directory a backup rather than an
    // upload that stopped half way, and the store will not list one without
    // it.
    std::fs::write(
        dir.join(wagon_snapshot::store::CHECKPOINT_FILE),
        br#"{"offsets":{}}"#,
    )
    .expect("write checkpoint");
}

async fn register(app: &Router, location: &std::path::Path) {
    let (status, body) = call(
        app,
        "PUT",
        "/v1/_snapshot/backups",
        Some(json!({"type": "fs", "settings": {"location": location.to_str().unwrap()}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `GET /v1/_snapshot/{repo}/{name}` used to destructure the name as `_which`
/// and list the whole repository whatever was asked about.
#[tokio::test]
async fn a_named_backup_describes_that_backup_and_not_the_repository() {
    let (app, _dirs, location) = fs_repo_app();
    register(&app, &location).await;
    put_backup(&location, "posts", "monday");
    put_backup(&location, "comments", "monday");
    put_backup(&location, "posts", "tuesday");

    let (status, body) = call(&app, "GET", "/v1/_snapshot/backups/tuesday", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshots = body["snapshots"].as_array().expect("snapshots");
    assert_eq!(
        snapshots.len(),
        1,
        "asking about one backup must not answer with every backup: {body}"
    );
    assert_eq!(snapshots[0]["snapshot"], "tuesday");
    assert_eq!(snapshots[0]["indices"], json!(["posts"]));

    // `_all` is how you ask for the repository.
    let (status, body) = call(&app, "GET", "/v1/_snapshot/backups/_all", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshots = body["snapshots"].as_array().expect("snapshots");
    assert_eq!(snapshots.len(), 2, "{body}");
    assert_eq!(snapshots[0]["snapshot"], "monday");
    assert_eq!(snapshots[0]["indices"], json!(["comments", "posts"]));
}

#[tokio::test]
async fn a_backup_the_repository_does_not_hold_is_404() {
    let (app, _dirs, location) = fs_repo_app();
    register(&app, &location).await;
    put_backup(&location, "posts", "monday");

    let (status, body) = call(&app, "GET", "/v1/_snapshot/backups/ghost", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an empty list would read as `it is there and holds nothing`: {body}"
    );
    assert_eq!(body["error"]["type"], "index_not_found");
}

#[tokio::test]
async fn all_is_refused_as_a_backup_name() {
    let (app, _dirs, location) = fs_repo_app();
    register(&app, &location).await;
    let (status, body) = call(&app, "PUT", "/v1/_snapshot/backups/_all", None).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a backup called `_all` could never be read back on its own: {body}"
    );
    assert_eq!(body["error"]["type"], "bad_request");
}

// ------------------------------------------- 3. created, not always updated ---

/// `_counters` answered `result: "updated"` even when it had just started the
/// record. The case worth seeing is a bump against an id nobody has ever
/// counted, which is nearly always a wrong id.
#[tokio::test]
async fn the_first_counter_write_says_created_and_the_next_says_updated() {
    let app = with_index().await;
    let bump = json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 1}]});

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(bump.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], "created");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(bump.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"], "updated");

    // A different id starts its own record.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(json!({"id": "p2", "ops": [{"kind": "incr", "name": "likes", "by": 1}]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], "created");
}

// -------------------------------------------------- 4. a real Retry-After ---

/// The header is derived from the refused caller's own bucket rather than
/// written down as a constant, so it cannot say one thing while the limiter
/// does another.
#[test]
fn retry_after_is_the_wait_the_limiter_will_actually_impose() {
    use std::time::{Duration, Instant};
    use wagon_api::ratelimit::RateLimiter;

    let limiter = RateLimiter::new(1, 2);
    let t = Instant::now();
    assert!(limiter.allow_at("a", t));
    assert!(limiter.allow_at("a", t));
    assert!(!limiter.allow_at("a", t), "the burst is spent");

    // One token a second, nothing in the bucket: one second.
    let wait = limiter.retry_after_secs_at("a", t);
    assert_eq!(wait, 1);

    // The promise the header makes: wait exactly that long and the next
    // request passes. A value that undershot would send a well-behaved
    // client straight back into a refusal.
    let later = t + Duration::from_secs(wait);
    assert!(
        limiter.allow_at("a", later),
        "a client that honoured Retry-After exactly was refused again"
    );

    // Rounds up and never reaches zero: `Retry-After` has one-second
    // resolution, so the only safe rounding is the one that waits too long.
    let fast = RateLimiter::new(1000, 1);
    let t = Instant::now();
    assert!(fast.allow_at("a", t));
    assert!(!fast.allow_at("a", t));
    let wait = fast.retry_after_secs_at("a", t);
    assert_eq!(wait, 1, "the real wait is 1ms, and 0 would be a lie");
    assert!(fast.allow_at("a", t + Duration::from_secs(wait)));
}

#[tokio::test]
async fn probes_are_not_rate_limited_on_an_open_server() {
    use wagon_api::ratelimit::RateLimiter;

    // A liveness probe that gets a 429 is a healthy pod that Kubernetes
    // kills. The secured path has always exempted probes; the open path --
    // `--rate-limit-rps` with no `--auth-file` -- did not, so a busy node
    // could be restarted for being busy. One token per second, then hammer.
    let limiter = RateLimiter::new(1, 1);
    let app = router(AppState::new(Arc::new(MemEngine::new())).with_rate_limit(limiter));

    for i in 0..20 {
        let (status, _) = call(&app, "GET", "/healthz", None).await;
        assert_eq!(status, StatusCode::OK, "/healthz refused on attempt {i}");
        let (status, _) = call(&app, "GET", "/readyz", None).await;
        assert_eq!(status, StatusCode::OK, "/readyz refused on attempt {i}");
    }
}

#[tokio::test]
async fn a_429_carries_the_window_the_limiter_computed() {
    use wagon_api::ratelimit::RateLimiter;

    let limiter = RateLimiter::new(1, 1);
    let app = router(AppState::new(Arc::new(MemEngine::new())).with_rate_limit(limiter.clone()));

    // Not a probe: probes are exempt from the limiter on an open server as
    // well as a secured one, which is what `probes_are_not_rate_limited_on
    // _an_open_server` below pins down. Any ordinary route will do here.
    let (status, _) = call(&app, "GET", "/v1/indices", None).await;
    assert_eq!(status, StatusCode::OK);

    let req = Request::builder()
        .method("GET")
        .uri("/v1/indices")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    let header = res
        .headers()
        .get("retry-after")
        .expect("a 429 without Retry-After invites an immediate retry")
        .to_str()
        .expect("Retry-After is ascii")
        .to_string();
    let secs: u64 = header.parse().expect("Retry-After is a number of seconds");
    assert!(secs >= 1, "Retry-After must not be zero");
    assert_eq!(
        secs,
        limiter.retry_after_secs("addr:unknown"),
        "the header must be what the limiter says, not a constant that \
         happens to agree with it"
    );
}

// ------------------------------------------------------ 5. what is this ---

/// `GET /` answers as Elasticsearch, with `version.number` set to the API
/// generation Wagon implements rather than to Wagon's own version. A native
/// client gets a native answer.
#[tokio::test]
async fn the_version_endpoint_names_the_server_and_its_version() {
    let app = router(AppState::new(Arc::new(MemEngine::new())));
    let (status, body) = call(&app, "GET", "/v1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "wagon");
    assert_eq!(body["api"], "v1");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        body["version"].as_str().is_some_and(|v| !v.is_empty()),
        "a version a client cannot read is not a version: {body}"
    );
}

/// Free, like the probes. A client reads this to decide what to send, which
/// includes deciding how to authenticate, so requiring authentication first
/// would be a circle.
#[test]
fn the_version_endpoint_needs_no_credentials() {
    use wagon_auth::request::{required, Required};
    assert_eq!(required("GET", "/v1"), Some(Required::Nothing));
    // And it has not made the rest of `/v1` free.
    assert_ne!(required("GET", "/v1/indices"), Some(Required::Nothing));
}

// -------------------------------- 6. a missing template is not a missing doc ---

/// Both are 404s and they mean opposite things: a wrong id or a write that
/// has not landed, against a template nobody registered on this cluster. A
/// client that can only tell them apart by matching on the message has no
/// contract.
#[tokio::test]
async fn a_missing_named_query_has_its_own_error_type() {
    let app = with_index().await;

    let (status, body) = call(&app, "GET", "/v1/q/no-such-template", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], "query_not_found");

    let (status, doc) = call(&app, "GET", "/v1/indices/posts/_doc/no-such-doc", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(doc["error"]["type"], "doc_not_found");

    assert_ne!(
        body["error"]["type"], doc["error"]["type"],
        "no such template and no such document must not be the same type"
    );
}

// ------------------------------------- the same two, on the real engine ---

/// `MemEngine` is the reference implementation and `TantivyEngine` is the one
/// a deployment runs. Items 1 and 3 both needed a change inside
/// `impl Engine for TantivyEngine`, which was owned by another change in
/// flight when these were written.
///
/// Remove the `#[ignore]` the moment that override lands. Until then these
/// two behaviours are covered on the reference engine only, and these tests
/// are here so that nobody has to reconstruct what the real engine owes.
fn tantivy_app() -> (Router, tempfile::TempDir) {
    use wagon_api::{EngineOptions, TantivyEngine};

    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    (router(AppState::new(Arc::new(engine))), dir)
}

#[tokio::test]
async fn tantivy_reads_a_counter_back() {
    let (app, _dir) = tantivy_app();
    let (status, body) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 7}]})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");

    let (status, body) = call(&app, "GET", "/v1/indices/posts/_counters/p1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["found"], true);
    assert_eq!(body["counters"]["likes"].as_f64(), Some(7.0));
    assert_eq!(body["counters"]["viewers"], json!([]));

    let (status, body) = call(&app, "GET", "/v1/indices/posts/_counters/ghost", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["found"], false);
    assert_eq!(body["counters"]["likes"].as_f64(), Some(0.0));
}

#[tokio::test]
async fn tantivy_says_created_on_the_first_counter_write() {
    let (app, _dir) = tantivy_app();
    let (status, body) = call(&app, "PUT", "/v1/indices/posts", Some(schema())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let bump = json!({"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 1}]});
    let (status, body) = call(
        &app,
        "POST",
        "/v1/indices/posts/_counters",
        Some(bump.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], "created");

    let (status, body) = call(&app, "POST", "/v1/indices/posts/_counters", Some(bump)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"], "updated");
}
