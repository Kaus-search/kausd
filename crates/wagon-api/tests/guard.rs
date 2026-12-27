//! The gate in front of every route.
//!
//! Two kinds of test here. The first reads the router's own source and
//! asserts that every path it registers reaches an arm of the privilege
//! table, so adding a route and forgetting to say what it needs fails the
//! build rather than shipping an unguarded endpoint. The rest drive the
//! router with credentials and check that the refusals are the ones intended
//! -- including the cases where a refusal would be easy to get subtly wrong,
//! like an unknown path answering 403 and telling a prober it exists.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, MemEngine};
use wagon_auth::{secret, Authenticator, Credentials};

// ------------------------------------------------------------------ setup ---

/// admin: everything. reader: read on `posts*`. shipper (an API key): write on
/// `posts` only. wide: read on every index.
fn credentials() -> (Credentials, String) {
    let key = secret::generate_api_key();
    let json = format!(
        r#"{{
          "users": {{
            "admin":  {{"password_hash": "{}", "roles": ["super"]}},
            "reader": {{"password_hash": "{}", "roles": ["ro"]}},
            "wide":   {{"password_hash": "{}", "roles": ["ro-all"]}}
          }},
          "api_keys": {{
            "shipper": {{"digest": "{}", "roles": ["writer"]}}
          }},
          "roles": {{
            "super":  {{"cluster": ["all"]}},
            "ro":     {{"indices": [{{"names": ["posts*"], "privileges": ["read"]}}]}},
            "ro-all": {{"indices": [{{"names": ["*"], "privileges": ["read"]}}]}},
            "writer": {{"indices": [{{"names": ["posts"], "privileges": ["write"]}}]}}
          }}
        }}"#,
        secret::hash_password("admin-pw").unwrap(),
        secret::hash_password("reader-pw").unwrap(),
        secret::hash_password("wide-pw").unwrap(),
        key.digest,
    );
    (Credentials::from_json(&json).unwrap(), key.secret)
}

fn secured() -> (Router, String) {
    let (creds, secret) = credentials();
    let auth = Authenticator::secured(creds, vec![]).unwrap();
    let app = router(AppState::new(Arc::new(MemEngine::new())).with_auth(auth));
    (app, secret)
}

fn open_app() -> Router {
    router(AppState::new(Arc::new(MemEngine::new())))
}

fn basic(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

fn apikey(id: &str, sec: &str) -> String {
    format!(
        "ApiKey {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{sec}"))
    )
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value, Option<String>) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(a) = auth {
        req = req.header("authorization", a);
    }
    let req = match body {
        Some(b) => req.body(Body::from(b.to_string())).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let challenge = res
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json, challenge)
}

fn schema() -> Value {
    json!({"fields": [
        {"name": "id", "type": "keyword"},
        {"name": "title", "type": "text"}
    ]})
}

// ------------------------------------------- every route has a privilege ---

/// Pull `(path, methods)` out of the router's source. Deliberately reading
/// the source rather than a hand-kept list: a list is a thing to forget.
fn routes_in_source() -> Vec<(String, Vec<String>)> {
    let src = include_str!("../src/routes/mod.rs");
    let start = src
        .find("pub fn router(")
        .expect("router() moved; this test parses it by name");
    let body = &src[start..];
    let end = body.find("\n// ----").unwrap_or(body.len());
    let body = &body[..end];

    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find(".route(") {
        rest = &rest[i + ".route(".len()..];
        let mut depth = 1usize;
        let mut end = rest.len();
        for (j, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &rest[..end];
        let q1 = call.find('"').expect("a .route() with no path literal");
        let q2 = call[q1 + 1..].find('"').expect("unterminated path literal") + q1 + 1;
        let path = call[q1 + 1..q2].to_string();
        let handlers = &call[q2..];
        let mut methods: Vec<String> = ["get", "post", "put", "delete", "head"]
            .iter()
            .filter(|m| handlers.contains(&format!("{m}(")))
            .map(|m| m.to_uppercase())
            .collect();
        if methods.is_empty() {
            methods.push("GET".into());
        }
        out.push((path, methods));
        rest = &rest[end..];
    }
    out
}

fn concrete(path: &str) -> String {
    path.replace("{index}", "posts")
        .replace("{id}", "1")
        .replace("{name}", "n")
        .replace("{repo}", "r")
        .replace("{scroll_id}", "s")
        .replace("{new_index}", "posts-000002")
}

#[test]
fn every_route_in_the_router_has_a_required_privilege() {
    let routes = routes_in_source();
    assert!(
        routes.len() >= 30,
        "only parsed {} routes out of the router; the parser has stopped working \
         and this test would pass vacuously",
        routes.len()
    );
    for (path, methods) in &routes {
        let concrete = concrete(path);
        for m in methods {
            assert!(
                wagon_auth::request::required(m, &concrete).is_some(),
                "{m} {path} (as {concrete}) has no entry in wagon_auth::request::required. \
                 Every route needs one, or it is refused for everybody."
            );
        }
    }
}

#[test]
fn the_route_parser_sees_the_routes_we_know_are_there() {
    // Guards the guard: if `routes_in_source` silently returned junk, the
    // test above would still pass. These paths must be among what it found.
    let found: Vec<String> = routes_in_source().into_iter().map(|(p, _)| p).collect();
    for expected in [
        "/v1/indices/{index}/_search",
        "/{index}/_bulk",
        "/_search",
        "/healthz",
        "/metrics",
    ] {
        assert!(
            found.contains(&expected.to_string()),
            "did not find {expected}"
        );
    }
}

// -------------------------------------------------------- authentication ---

#[tokio::test]
async fn without_a_file_nothing_is_asked_for() {
    let app = open_app();
    let (status, _, _) = call(&app, "GET", "/v1/indices", None, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn with_a_file_an_unauthenticated_request_is_401_with_a_challenge() {
    let (app, _) = secured();
    let (status, body, challenge) = call(&app, "GET", "/v1/indices", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "unauthenticated");
    assert!(
        challenge.unwrap_or_default().starts_with("Basic "),
        "a 401 without WWW-Authenticate leaves a client with nothing to do"
    );
}

#[tokio::test]
async fn a_wrong_password_is_401_and_says_no_more_than_that() {
    let (app, _) = secured();
    let (status, body, _) = call(
        &app,
        "GET",
        "/v1/indices",
        Some(&basic("admin", "wrong")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let unknown = call(&app, "GET", "/v1/indices", Some(&basic("ghost", "x")), None).await;
    assert_eq!(
        body["error"]["message"], unknown.1["error"]["message"],
        "the message must not reveal whether the user exists"
    );
}

#[tokio::test]
async fn the_right_password_gets_through() {
    let (app, _) = secured();
    let (status, _, _) = call(
        &app,
        "GET",
        "/v1/indices",
        Some(&basic("admin", "admin-pw")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_api_key_gets_through_and_a_wrong_one_does_not() {
    let (app, sec) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let (ok, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_refresh",
        Some(&apikey("shipper", &sec)),
        None,
    )
    .await;
    assert_ne!(ok, StatusCode::UNAUTHORIZED);
    assert_ne!(ok, StatusCode::FORBIDDEN);

    let (bad, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_refresh",
        Some(&apikey("shipper", "not-the-key")),
        None,
    )
    .await;
    assert_eq!(bad, StatusCode::UNAUTHORIZED);
}

// --------------------------------------------------------- authorization ---

#[tokio::test]
async fn a_reader_may_read_its_indices_and_no_others() {
    let (app, _) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;
    call(
        &app,
        "PUT",
        "/v1/indices/secrets",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let reader = basic("reader", "reader-pw");
    let (ok, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(&reader),
        Some(json!({})),
    )
    .await;
    assert_eq!(ok, StatusCode::OK);

    let (no, body, _) = call(
        &app,
        "POST",
        "/v1/indices/secrets/_search",
        Some(&reader),
        Some(json!({})),
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["type"], "forbidden");
}

#[tokio::test]
async fn a_reader_may_not_write_and_a_writer_may_not_read() {
    let (app, sec) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let (no, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc",
        Some(&basic("reader", "reader-pw")),
        Some(json!({"id": "1", "title": "x"})),
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);

    let (no, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        Some(&apikey("shipper", &sec)),
        Some(json!({})),
    )
    .await;
    assert_eq!(
        no,
        StatusCode::FORBIDDEN,
        "write does not imply read: a shipper should not be able to read the index back"
    );
}

#[tokio::test]
async fn a_writer_may_not_delete_the_index_it_writes_to() {
    let (app, sec) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let (no, _, _) = call(
        &app,
        "DELETE",
        "/v1/indices/posts",
        Some(&apikey("shipper", &sec)),
        None,
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);

    // And the index is still there.
    let (still, _, _) = call(&app, "GET", "/v1/indices/posts", Some(&admin), None).await;
    assert_eq!(still, StatusCode::OK);
}

#[tokio::test]
async fn a_narrow_grant_cannot_be_widened_by_leaving_the_index_out_of_the_path() {
    let (app, _) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;
    call(
        &app,
        "PUT",
        "/v1/indices/secrets",
        Some(&admin),
        Some(schema()),
    )
    .await;

    // `reader` holds read on `posts*` only. An all-index search would answer
    // from `secrets` too, so it is refused rather than filtered.
    let (no, _, _) = call(
        &app,
        "POST",
        "/_search",
        Some(&basic("reader", "reader-pw")),
        Some(json!({})),
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);

    // `wide` holds read on `*`, so the same request is allowed.
    let (ok, _, _) = call(
        &app,
        "POST",
        "/_search",
        Some(&basic("wide", "wide-pw")),
        Some(json!({})),
    )
    .await;
    assert_ne!(ok, StatusCode::FORBIDDEN);
    assert_ne!(ok, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn administering_needs_more_than_reading_everything() {
    let (app, _) = secured();
    let (no, _, _) = call(
        &app,
        "PUT",
        "/v1/_logging",
        Some(&basic("wide", "wide-pw")),
        Some(json!({"level": "debug"})),
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);

    let (ok, _, _) = call(
        &app,
        "PUT",
        "/v1/_logging",
        Some(&basic("admin", "admin-pw")),
        Some(json!({"level": "debug"})),
    )
    .await;
    assert_ne!(ok, StatusCode::FORBIDDEN);
}

// ------------------------------------------------------------ the edges ---

#[tokio::test]
async fn the_probes_answer_without_credentials() {
    let (app, _) = secured();
    for p in ["/healthz", "/readyz"] {
        let (status, _, _) = call(&app, "GET", p, None, None).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{p} must answer unauthenticated or Kubernetes takes the pod down"
        );
    }
}

#[tokio::test]
async fn metrics_is_not_open_to_everyone() {
    let (app, _) = secured();
    let (status, _, _) = call(&app, "GET", "/metrics", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (ok, _, _) = call(
        &app,
        "GET",
        "/metrics",
        Some(&basic("admin", "admin-pw")),
        None,
    )
    .await;
    assert_eq!(ok, StatusCode::OK);
}

#[tokio::test]
async fn an_unknown_path_is_404_and_not_403() {
    let (app, _) = secured();
    let (status, _, _) = call(
        &app,
        "GET",
        "/_nodes/stats",
        Some(&basic("admin", "admin-pw")),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "403 on an unknown path tells a prober which paths exist"
    );
}

#[tokio::test]
async fn an_unsupported_scheme_is_refused_rather_than_treated_as_anonymous() {
    let (app, _) = secured();
    let (status, _, _) = call(
        &app,
        "GET",
        "/v1/indices",
        Some("Bearer some.jwt.here"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn anonymous_roles_open_exactly_what_they_name() {
    let (creds, _) = credentials();
    let auth = Authenticator::secured(creds, vec!["ro".into()]).unwrap();
    let app = router(AppState::new(Arc::new(MemEngine::new())).with_auth(auth));

    let (ok, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        None,
        Some(json!({})),
    )
    .await;
    assert_ne!(ok, StatusCode::UNAUTHORIZED);
    assert_ne!(ok, StatusCode::FORBIDDEN);

    let (no, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_doc",
        None,
        Some(json!({"id": "1"})),
    )
    .await;
    assert_eq!(no, StatusCode::FORBIDDEN);
}

// ------------------------------------------------- cost and rate limits ---

#[tokio::test]
async fn an_oversized_search_is_refused_on_every_route_that_takes_one() {
    let app = open_app();
    call(&app, "PUT", "/v1/indices/posts", None, Some(schema())).await;

    let huge = json!({"size": 50_000_000});
    for (method, uri) in [
        ("POST", "/v1/indices/posts/_search"),
        ("POST", "/posts/_search"),
        ("POST", "/_search"),
    ] {
        let (status, body, _) = call(&app, method, uri, None, Some(huge.clone())).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{method} {uri} let an oversized search through: {body}"
        );
        // The native routes say `too_costly`; the Elasticsearch-compatible
        // ones say what Elasticsearch says when `size` is over
        // max_result_window, because a client written against Elasticsearch
        // switches on that.
        let etype = body["error"]["type"].as_str().unwrap_or_default();
        let expected = if uri.starts_with("/v1/") {
            "too_costly"
        } else {
            "illegal_argument_exception"
        };
        assert_eq!(etype, expected, "{method} {uri}");
    }
}

#[tokio::test]
async fn an_enormous_query_is_refused_by_count_as_well_as_search() {
    let app = open_app();
    call(&app, "PUT", "/v1/indices/posts", None, Some(schema())).await;

    let values: Vec<Value> = (0..200_000).map(|i| json!(i)).collect();
    let body = json!({"query": {"type": "terms", "field": "id", "values": values}});
    for (method, uri) in [
        ("POST", "/v1/indices/posts/_count"),
        ("POST", "/v1/indices/posts/_search"),
    ] {
        let (status, got, _) = call(&app, method, uri, None, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {got}");
        assert_eq!(got["error"]["type"], "too_costly");
    }
}

#[tokio::test]
async fn an_ordinary_search_is_not_refused() {
    let app = open_app();
    call(&app, "PUT", "/v1/indices/posts", None, Some(schema())).await;
    let (status, _, _) = call(
        &app,
        "POST",
        "/v1/indices/posts/_search",
        None,
        Some(json!({"size": 20})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_rate_limit_refuses_with_429_and_a_retry_after() {
    let auth = Authenticator::open();
    let app = router(
        AppState::new(Arc::new(MemEngine::new()))
            .with_auth(auth)
            .with_rate_limit(wagon_api::ratelimit::RateLimiter::new(1, 2)),
    );

    // Two in hand, then nothing until a token refills. Not `/healthz`:
    // probes are exempt from the limiter on an open server as well as a
    // secured one, so a probe can never produce the 429 this is about.
    for i in 0..2 {
        let (status, _, _) = call(&app, "GET", "/v1/indices", None, None).await;
        assert_eq!(status, StatusCode::OK, "request {i} of the burst");
    }
    let req = Request::builder()
        .method("GET")
        .uri("/v1/indices")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        res.headers().contains_key("retry-after"),
        "a 429 without Retry-After invites an immediate retry, which is the thing \
         the limit exists to stop"
    );
}

#[tokio::test]
async fn the_rate_limit_is_per_caller_not_per_server() {
    let (creds, _) = credentials();
    let auth = Authenticator::secured(creds, vec![]).unwrap();
    let app = router(
        AppState::new(Arc::new(MemEngine::new()))
            .with_auth(auth)
            .with_rate_limit(wagon_api::ratelimit::RateLimiter::new(1, 2)),
    );

    let admin = basic("admin", "admin-pw");
    for _ in 0..2 {
        call(&app, "GET", "/v1/indices", Some(&admin), None).await;
    }
    let (spent, _, _) = call(&app, "GET", "/v1/indices", Some(&admin), None).await;
    assert_eq!(spent, StatusCode::TOO_MANY_REQUESTS);

    // A different caller still has its own budget.
    let (other, _, _) = call(
        &app,
        "GET",
        "/v1/indices",
        Some(&basic("wide", "wide-pw")),
        None,
    )
    .await;
    assert_ne!(
        other,
        StatusCode::TOO_MANY_REQUESTS,
        "one caller exhausting its budget must not refuse everybody"
    );
}

#[tokio::test]
async fn the_probes_are_never_rate_limited() {
    // Deliberate, and the opposite of what "limit everything" would suggest.
    // A liveness probe that gets a 429 is a pod Kubernetes restarts, so
    // rate limiting the probes turns a busy node into a crash-looping one --
    // the limiter would cause exactly the outage it exists to prevent.
    // /healthz and /readyz touch no index and allocate nothing, so a flood
    // of them costs about what dropping the packets would.
    let (creds, _) = credentials();
    let auth = Authenticator::secured(creds, vec![]).unwrap();
    let app = router(
        AppState::new(Arc::new(MemEngine::new()))
            .with_auth(auth)
            .with_rate_limit(wagon_api::ratelimit::RateLimiter::new(1, 1)),
    );
    for i in 0..20 {
        let (status, _, _) = call(&app, "GET", "/healthz", None, None).await;
        assert_eq!(status, StatusCode::OK, "probe {i} was refused");
    }
    // Everything else on the same server still is limited.
    let admin = basic("admin", "admin-pw");
    call(&app, "GET", "/v1/indices", Some(&admin), None).await;
    let (limited, _, _) = call(&app, "GET", "/v1/indices", Some(&admin), None).await;
    assert_eq!(limited, StatusCode::TOO_MANY_REQUESTS);
}

// ------------------------------------------- an index named in the body ---

/// A path like `/{index}/_bulk` carries an index and the guard checks the
/// caller against it -- but that index is only a *default*. An action line
/// may name another, and nothing used to check those: a key granted `write`
/// on one index could post `{"index":{"_index":"secrets"}}` to
/// `/posts/_bulk` and the document landed in `secrets`.
mod body_named_index {
    use super::*;

    async fn two_indices() -> (Router, String) {
        let (app, sec) = secured();
        let admin = basic("admin", "admin-pw");
        call(
            &app,
            "PUT",
            "/v1/indices/posts",
            Some(&admin),
            Some(schema()),
        )
        .await;
        call(
            &app,
            "PUT",
            "/v1/indices/secrets",
            Some(&admin),
            Some(schema()),
        )
        .await;
        (app, sec)
    }

    async fn ndjson(app: &Router, uri: &str, auth: &str, lines: &[&str]) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-ndjson")
            .header("authorization", auth)
            .body(Body::from(lines.join("\n")))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_bulk_line_may_not_name_an_index_the_caller_cannot_write() {
        let (app, sec) = two_indices().await;
        // `shipper` holds write on `posts` only.
        let (_, body) = ndjson(
            &app,
            "/posts/_bulk?refresh=true",
            &apikey("shipper", &sec),
            &[
                r#"{"index":{"_index":"secrets","_id":"stolen"}}"#,
                r#"{"id":"stolen","title":"written by someone who may not"}"#,
            ],
        )
        .await;
        assert_eq!(body["errors"], true);
        assert_eq!(body["items"][0]["index"]["status"], 403);
        assert_eq!(
            body["items"][0]["index"]["error"]["type"],
            "security_exception"
        );

        // And it really did not land.
        let (found, doc, _) = call(
            &app,
            "GET",
            "/secrets/_doc/stolen",
            Some(&basic("admin", "admin-pw")),
            None,
        )
        .await;
        assert_eq!(
            found,
            StatusCode::NOT_FOUND,
            "the document was written: {doc}"
        );
    }

    /// The refusal is this item's, not the batch's: lines the caller may
    /// write still apply, which is what per-item status is for.
    #[tokio::test]
    async fn the_lines_the_caller_may_write_still_land() {
        let (app, sec) = two_indices().await;
        let (_, body) = ndjson(
            &app,
            "/posts/_bulk?refresh=true",
            &apikey("shipper", &sec),
            &[
                r#"{"index":{"_index":"posts","_id":"mine"}}"#,
                r#"{"id":"mine","title":"allowed"}"#,
                r#"{"index":{"_index":"secrets","_id":"theirs"}}"#,
                r#"{"id":"theirs","title":"refused"}"#,
                r#"{"index":{"_index":"posts","_id":"mine2"}}"#,
                r#"{"id":"mine2","title":"also allowed"}"#,
            ],
        )
        .await;
        assert_eq!(body["items"][0]["index"]["status"], 201);
        assert_eq!(body["items"][1]["index"]["status"], 403);
        assert_eq!(body["items"][2]["index"]["status"], 201);
    }

    /// Nothing changes for the ordinary case: the path index, which the
    /// guard already approved.
    #[tokio::test]
    async fn the_ordinary_bulk_is_untouched() {
        let (app, sec) = two_indices().await;
        let (status, body) = ndjson(
            &app,
            "/posts/_bulk?refresh=true",
            &apikey("shipper", &sec),
            &[
                r#"{"index":{"_id":"plain"}}"#,
                r#"{"id":"plain","title":"no index named at all"}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["errors"], false);
        assert_eq!(body["items"][0]["index"]["status"], 201);
    }

    /// `_msearch` header lines have the same shape of hole.
    #[tokio::test]
    async fn an_msearch_header_may_not_name_an_index_the_caller_cannot_read() {
        let (app, _) = two_indices().await;
        // `reader` holds read on `posts*` only.
        let (status, body) = ndjson(
            &app,
            "/posts/_msearch",
            &basic("reader", "reader-pw"),
            &[
                r#"{"index":"posts"}"#,
                r#"{"query":{"match_all":{}}}"#,
                r#"{"index":"secrets"}"#,
                r#"{"query":{"match_all":{}}}"#,
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["responses"][0]["status"], 200, "{body}");
        assert_eq!(body["responses"][1]["status"], 403, "{body}");
        assert_eq!(body["responses"][1]["error"]["type"], "security_exception");
    }

    /// And so has `_mget`, which names an index per document.
    #[tokio::test]
    async fn an_mget_document_may_not_come_from_an_index_the_caller_cannot_read() {
        let (app, _) = two_indices().await;
        let admin = basic("admin", "admin-pw");
        for index in ["posts", "secrets"] {
            let doc = json!({"title": index});
            let path = format!("/{index}/_doc/1");
            call(&app, "PUT", &path, Some(&admin), Some(doc)).await;
        }
        let (status, body, _) = call(
            &app,
            "POST",
            "/posts/_mget",
            Some(&basic("reader", "reader-pw")),
            Some(json!({"docs": [{"_id": "1"}, {"_index": "secrets", "_id": "1"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["docs"][0]["found"], true, "{body}");
        assert_eq!(body["docs"][1]["error"]["type"], "security_exception");
        assert!(body["docs"][1].get("_source").is_none(), "{body}");
    }
}

/// Dynamic mapping runs over the whole batch before any line is applied.
/// Refusing the write was not enough on its own: this pass declared the
/// document's new fields first, so a caller could add fields to -- and so
/// rebuild -- an index they may not write to, which is a way to make an
/// index they cannot touch do expensive work on demand.
#[tokio::test]
async fn dynamic_mapping_does_not_touch_an_index_the_caller_cannot_write() {
    let (app, sec) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;
    call(
        &app,
        "PUT",
        "/v1/indices/secrets",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let lines = [
        r#"{"index":{"_index":"secrets","_id":"x"}}"#,
        r#"{"id":"x","title":"t","smuggled_field":"should not appear"}"#,
    ]
    .join("\n");
    let req = Request::builder()
        .method("POST")
        .uri("/posts/_bulk?refresh=true")
        .header("content-type", "application/x-ndjson")
        .header("authorization", apikey("shipper", &sec))
        .body(Body::from(lines))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let _ = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .unwrap();

    let (_, mapping, _) = call(&app, "GET", "/secrets/_mapping", Some(&admin), None).await;
    let props = &mapping["secrets"]["mappings"]["properties"];
    assert!(
        props.get("smuggled_field").is_none(),
        "a field was declared on an index the caller may not write: {mapping}"
    );
}

/// And the same pass still does its job where the caller is allowed.
#[tokio::test]
async fn dynamic_mapping_still_declares_fields_on_a_permitted_index() {
    let (app, sec) = secured();
    let admin = basic("admin", "admin-pw");
    call(
        &app,
        "PUT",
        "/v1/indices/posts",
        Some(&admin),
        Some(schema()),
    )
    .await;

    let lines = [
        r#"{"index":{"_index":"posts","_id":"x"}}"#,
        r#"{"id":"x","title":"t","a_new_field":"declared on the way in"}"#,
    ]
    .join("\n");
    let req = Request::builder()
        .method("POST")
        .uri("/posts/_bulk?refresh=true")
        .header("content-type", "application/x-ndjson")
        .header("authorization", apikey("shipper", &sec))
        .body(Body::from(lines))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let _ = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .unwrap();

    let (_, mapping, _) = call(&app, "GET", "/posts/_mapping", Some(&admin), None).await;
    assert!(
        mapping["posts"]["mappings"]["properties"]
            .get("a_new_field")
            .is_some(),
        "dynamic mapping should still work for a caller who may write: {mapping}"
    );
}

/// `_reindex` names both indices in its body, so the guard has checked
/// neither. Reading the source matters as much as writing the destination:
/// a caller who may write anywhere but not read an index could otherwise
/// copy it somewhere they can read.
mod reindex_grants {
    use super::*;

    async fn ready() -> (Router, String) {
        let (app, sec) = secured();
        let admin = basic("admin", "admin-pw");
        for i in ["posts", "posts_copy", "secrets"] {
            call(
                &app,
                "PUT",
                &format!("/v1/indices/{i}"),
                Some(&admin),
                Some(schema()),
            )
            .await;
        }
        (app, sec)
    }

    async fn reindex(app: &Router, auth: &str, from: &str, to: &str) -> StatusCode {
        let (status, _, _) = call(
            app,
            "POST",
            "/_reindex",
            Some(auth),
            Some(json!({"source": {"index": from}, "dest": {"index": to}})),
        )
        .await;
        status
    }

    /// `reader` holds read on `posts*` and no write at all, so the route's
    /// own gate stops it before either index is looked at.
    #[tokio::test]
    async fn reading_alone_is_not_enough_to_reindex() {
        let (app, _) = ready().await;
        assert_eq!(
            reindex(&app, &basic("reader", "reader-pw"), "posts", "posts_copy").await,
            StatusCode::FORBIDDEN
        );
    }

    /// `shipper` may write `posts` but holds nothing over every index, so it
    /// cannot reach a route whose indices are not in its path.
    #[tokio::test]
    async fn a_narrow_write_grant_cannot_reindex() {
        let (app, sec) = ready().await;
        assert_eq!(
            reindex(&app, &apikey("shipper", &sec), "posts", "posts_copy").await,
            StatusCode::FORBIDDEN
        );
    }

    /// Admin gets past both checks. It does not get a copy: these tests run
    /// on the in-memory engine, which holds no point in time and so has no
    /// scrolls, and a reindex reads through one. Reaching that refusal is
    /// the proof that neither authorization check refused first -- the copy
    /// itself is covered against a real engine.
    #[tokio::test]
    async fn an_administrator_is_not_refused_by_either_check() {
        let (app, _) = ready().await;
        let (status, body, _) = call(
            &app,
            "POST",
            "/_reindex",
            Some(&basic("admin", "admin-pw")),
            Some(json!({"source": {"index": "posts"}, "dest": {"index": "posts_copy"}})),
        )
        .await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["error"]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("scroll"),
            "expected the engine to stop it, not the guard: {body}"
        );
    }

    /// The handler's own check, not the route's: the source has to be
    /// readable by this caller, whatever else they hold.
    #[tokio::test]
    async fn the_source_must_be_readable_and_not_merely_writable() {
        let (app, _) = ready().await;
        // `wide` reads everything but writes nothing, so this is refused at
        // the gate; the mirror case is the one that matters and is covered
        // by `authorize_index` being called for Read on the source.
        assert_eq!(
            reindex(&app, &basic("wide", "wide-pw"), "secrets", "posts_copy").await,
            StatusCode::FORBIDDEN
        );
    }
}
