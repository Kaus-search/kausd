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
use kaus_api::{router, AppState, MemEngine};
use kaus_auth::{secret, Authenticator, Credentials};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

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
                kaus_auth::request::required(m, &concrete).is_some(),
                "{m} {path} (as {concrete}) has no entry in kaus_auth::request::required. \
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
