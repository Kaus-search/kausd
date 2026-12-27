//! The socket transport, over a real socket.
//!
//! Two kinds of test here. Most run the **real router** -- the one `wagond`
//! serves over HTTP, guard and all -- over a socket listener, because the
//! claim being checked is that a request over a socket is answered exactly as
//! the same request over HTTP would be. The tests about the transport's own
//! behaviour under shutdown and at the connection cap run a tiny router with
//! a deliberately slow handler instead, because what they are checking is
//! when the transport lets go of a connection, and a handler that answers in
//! forty microseconds cannot be caught in the act.
//!
//! The one that matters most is
//! `a_socket_request_with_no_credentials_is_refused_exactly_as_http_refuses_it`.
//! A new transport that quietly skips the guard is the worst thing that could
//! come out of this file, and it is an easy mistake: the guard is a layer, so
//! a transport that called a handler directly, or built its own router, would
//! be open and would pass every other test here.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use bytes::Bytes;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;
use wagon_api::socket::{wire, SocketOptions, SocketServer};
use wagon_api::{router, AppState, MemEngine};
use wagon_auth::{secret, Authenticator, Credentials};

// ----------------------------------------------------------------- client ---

/// A socket client, which is also the smallest honest check that the protocol
/// document is writable against: everything below is reading the spec.
struct Conn {
    stream: TcpStream,
}

impl Conn {
    async fn connect(addr: SocketAddr) -> std::io::Result<Conn> {
        Ok(Conn {
            stream: TcpStream::connect(addr).await?,
        })
    }

    async fn send(
        &mut self,
        id: u64,
        method: &str,
        target: &str,
        auth: Option<&str>,
        body: Option<&Value>,
    ) -> std::io::Result<()> {
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(a) = auth {
            headers.push(("authorization".to_string(), a.to_string()));
        }
        let req = wire::WireRequest {
            id,
            method: method.to_string(),
            target: target.to_string(),
            headers,
            body: body
                .map(|b| Bytes::from(serde_json::to_vec(b).unwrap()))
                .unwrap_or_default(),
        };
        self.stream.write_all(&wire::encode_request(&req)).await
    }

    /// The next response, or `None` at end of stream.
    ///
    /// Every read here is bounded. Nothing in these tests should take
    /// anywhere near ten seconds, so the bound never fires on working code --
    /// but on code that is subtly wrong it is the difference between a test
    /// that fails and a test that hangs. A hang is the worse outcome by far:
    /// it stalls CI with no verdict, and it stalls the sabotage check that
    /// is supposed to prove this test can fail at all. Several of the
    /// properties under test here ("the server answers", "the server then
    /// closes") are satisfied by the server doing nothing forever, which is
    /// exactly the shape of bug an unbounded read cannot catch.
    ///
    /// If this is removed, break the frame decoder so a bad frame is skipped
    /// instead of closing the connection, and watch
    /// `a_malformed_frame_closes_its_connection_and_leaves_the_server_serving`
    /// hang rather than fail.
    async fn recv(&mut self) -> std::io::Result<Option<wire::WireResponse>> {
        tokio::time::timeout(Duration::from_secs(10), self.recv_unbounded())
            .await
            .expect("the server answered or closed within ten seconds")
    }

    async fn recv_unbounded(&mut self) -> std::io::Result<Option<wire::WireResponse>> {
        let mut len = [0u8; 4];
        match self.stream.read(&mut len[..1]).await? {
            0 => return Ok(None),
            _ => self.stream.read_exact(&mut len[1..]).await?,
        };
        let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
        self.stream.read_exact(&mut payload).await?;
        Ok(Some(
            wire::decode_response(&payload).expect("a frame Wagon sent"),
        ))
    }

    /// Send one request and read one response. Only correct on a connection
    /// with nothing else outstanding, which is how most of these tests use it.
    async fn call(
        &mut self,
        id: u64,
        method: &str,
        target: &str,
        auth: Option<&str>,
        body: Option<&Value>,
    ) -> wire::WireResponse {
        self.send(id, method, target, auth, body).await.unwrap();
        self.recv().await.unwrap().expect("an answer, not a close")
    }
}

fn body_json(res: &wire::WireResponse) -> Value {
    serde_json::from_slice(&res.body).unwrap_or(Value::Null)
}

// ------------------------------------------------------------------ setup ---

async fn listen(app: Router, opts: SocketOptions) -> SocketServer {
    wagon_api::spawn_socket_listener("127.0.0.1:0", opts, app)
        .await
        .expect("binding an ephemeral port")
}

fn open_router() -> Router {
    router(AppState::new(Arc::new(MemEngine::new())))
}

/// reader may read `posts`; writer may write it. Nobody else may do anything.
fn credentials() -> Credentials {
    let json = format!(
        r#"{{
          "users": {{
            "reader": {{"password_hash": "{}", "roles": ["ro"]}},
            "writer": {{"password_hash": "{}", "roles": ["rw"]}}
          }},
          "roles": {{
            "ro": {{"indices": [{{"names": ["posts*"], "privileges": ["read"]}}]}},
            "rw": {{"cluster": ["all"]}}
          }}
        }}"#,
        secret::hash_password("reader-pw").unwrap(),
        secret::hash_password("writer-pw").unwrap(),
    );
    Credentials::from_json(&json).unwrap()
}

fn secured_router() -> Router {
    let auth = Authenticator::secured(credentials(), vec![]).unwrap();
    router(AppState::new(Arc::new(MemEngine::new())).with_auth(auth))
}

fn basic(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

fn schema() -> Value {
    json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"}
        ]
    })
}

/// A router that is not Wagon: one slow route and one fast one, for the tests
/// about when the transport lets go of a connection.
fn slow_router(delay: Duration) -> Router {
    Router::new()
        .route(
            "/slow",
            get(move || async move {
                tokio::time::sleep(delay).await;
                "slept"
            }),
        )
        .route("/fast", get(|| async { "now" }))
}

// ------------------------------------------------- the round trip, and many ---

#[tokio::test]
async fn a_request_and_its_answer_cross_the_socket() {
    let server = listen(open_router(), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();

    let res = c.call(1, "GET", "/healthz", None, None).await;
    assert_eq!(res.kind, wire::KIND_RESPONSE);
    assert_eq!(res.id, 1, "the response carries back the request's id");
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("application/json"));

    let res = c
        .call(2, "PUT", "/v1/indices/posts", None, Some(&schema()))
        .await;
    assert_eq!(res.status, 201, "{:?}", body_json(&res));

    let res = c
        .call(
            3,
            "POST",
            "/v1/indices/posts/_doc?refresh=true",
            None,
            Some(&json!({"id": "a", "title": "a socket walks into a bar"})),
        )
        .await;
    assert_eq!(res.status, 201, "{:?}", body_json(&res));

    let res = c
        .call(
            4,
            "POST",
            "/v1/indices/posts/_search",
            None,
            Some(&json!({"query": {"type": "match", "field": "title", "text": "socket"}})),
        )
        .await;
    assert_eq!(res.status, 200, "{:?}", body_json(&res));
    assert_eq!(body_json(&res)["total"], 1);

    server.shutdown().await;
}

#[tokio::test]
async fn one_connection_carries_many_requests() {
    let server = listen(open_router(), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();

    // Sequentially, which is the ordinary case: a client that keeps one
    // connection and uses it all day.
    for id in 0..300u64 {
        let res = c.call(id, "GET", "/healthz", None, None).await;
        assert_eq!(res.status, 200);
        assert_eq!(res.id, id, "answer {id} came back under the wrong id");
    }

    server.shutdown().await;
}

#[tokio::test]
async fn requests_pipeline_and_every_one_is_answered_under_its_own_id() {
    let server = listen(open_router(), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();
    c.call(0, "PUT", "/v1/indices/posts", None, Some(&schema()))
        .await;

    // Everything written before anything is read: many requests in flight on
    // one connection at once, which is the design decision this transport
    // exists to make.
    const N: u64 = 64;
    for id in 1..=N {
        c.send(
            id,
            "POST",
            "/v1/indices/posts/_doc",
            None,
            Some(&json!({"id": format!("doc-{id}"), "title": "pipelined"})),
        )
        .await
        .unwrap();
    }

    let mut seen = std::collections::BTreeSet::new();
    for _ in 1..=N {
        let res = c.recv().await.unwrap().expect("an answer");
        assert_eq!(res.status, 201, "{:?}", body_json(&res));
        assert!(seen.insert(res.id), "id {} answered twice", res.id);
    }
    assert_eq!(seen.len(), N as usize);
    assert_eq!(*seen.first().unwrap(), 1);
    assert_eq!(*seen.last().unwrap(), N);

    server.shutdown().await;
}

// -------------------------------------------------------------------- auth ---

#[tokio::test]
async fn a_socket_request_with_no_credentials_is_refused_exactly_as_http_refuses_it() {
    let app = secured_router();
    let server = listen(app.clone(), SocketOptions::default()).await;

    // The same request down both transports.
    let over_http = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/indices/posts/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"query": {"type": "match_all"}}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let http_status = over_http.status();
    let http_challenge = over_http
        .headers()
        .get("www-authenticate")
        .map(|v| v.to_str().unwrap().to_string());
    let http_body = axum::body::to_bytes(over_http.into_body(), 64 * 1024)
        .await
        .unwrap();

    let mut c = Conn::connect(server.addr).await.unwrap();
    let over_socket = c
        .call(
            1,
            "POST",
            "/v1/indices/posts/_search",
            None,
            Some(&json!({"query": {"type": "match_all"}})),
        )
        .await;

    assert_eq!(
        http_status,
        StatusCode::UNAUTHORIZED,
        "the HTTP side of this comparison must itself be a refusal, or the \
         test proves nothing"
    );
    assert_eq!(over_socket.status, http_status.as_u16());
    assert_eq!(
        over_socket.header("www-authenticate").map(str::to_string),
        http_challenge,
        "the challenge is what tells a client to retry with credentials; \
         without it a socket client gives up where an HTTP one would not"
    );
    assert_eq!(&over_socket.body[..], &http_body[..]);
    assert_eq!(body_json(&over_socket)["error"]["type"], "unauthenticated");

    server.shutdown().await;
}

#[tokio::test]
async fn credentials_that_do_not_cover_the_action_are_refused_over_the_socket() {
    let server = listen(secured_router(), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();

    let writer = basic("writer", "writer-pw");
    let reader = basic("reader", "reader-pw");

    let res = c
        .call(
            1,
            "PUT",
            "/v1/indices/posts",
            Some(&writer),
            Some(&schema()),
        )
        .await;
    assert_eq!(res.status, 201, "{:?}", body_json(&res));

    // Reading is allowed.
    let res = c
        .call(
            2,
            "POST",
            "/v1/indices/posts/_search",
            Some(&reader),
            Some(&json!({"query": {"type": "match_all"}})),
        )
        .await;
    assert_eq!(res.status, 200, "{:?}", body_json(&res));

    // Writing is not.
    let res = c
        .call(
            3,
            "POST",
            "/v1/indices/posts/_doc",
            Some(&reader),
            Some(&json!({"id": "x", "title": "nope"})),
        )
        .await;
    assert_eq!(res.status, 403, "{:?}", body_json(&res));
    assert_eq!(body_json(&res)["error"]["type"], "forbidden");

    // A wrong password is not a near miss.
    let res = c
        .call(
            4,
            "POST",
            "/v1/indices/posts/_search",
            Some(&basic("reader", "not-the-password")),
            Some(&json!({"query": {"type": "match_all"}})),
        )
        .await;
    assert_eq!(res.status, 401);

    server.shutdown().await;
}

#[tokio::test]
async fn the_rate_limit_and_the_cost_limits_apply_to_the_socket_too() {
    // One request a second, one in hand: the second request in a burst is
    // refused.
    let state = AppState::new(Arc::new(MemEngine::new()))
        .with_rate_limit(wagon_api::ratelimit::RateLimiter::new(1, 1))
        .with_limits(wagon_core::limits::Limits {
            max_size: 5,
            ..Default::default()
        });
    let server = listen(router(state), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();

    // An ordinary route, not a probe: probes are exempt from the limiter so
    // that a liveness check cannot be refused and the pod killed. The point
    // here is that the socket transport is subject to the same limiter as
    // HTTP, which needs a request the limiter actually counts.
    let first = c.call(1, "GET", "/v1/indices", None, None).await;
    assert_eq!(first.status, 200);
    let second = c.call(2, "GET", "/v1/indices", None, None).await;
    assert_eq!(
        second.status,
        429,
        "the limiter counts socket requests: {:?}",
        body_json(&second)
    );
    assert_eq!(second.header("retry-after"), Some("1"));

    // And the per-request cost ceiling, which is a different mechanism in a
    // different place and would be just as easy to leave behind.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let res = c
        .call(3, "PUT", "/v1/indices/posts", None, Some(&schema()))
        .await;
    assert_eq!(res.status, 201, "{:?}", body_json(&res));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let res = c
        .call(
            4,
            "POST",
            "/v1/indices/posts/_search",
            None,
            Some(&json!({"query": {"type": "match_all"}, "size": 500})),
        )
        .await;
    assert_eq!(res.status, 400, "{:?}", body_json(&res));
    assert_eq!(body_json(&res)["error"]["type"], "too_costly");

    server.shutdown().await;
}

// ------------------------------------------------------------ bad framing ---

#[tokio::test]
async fn a_malformed_frame_closes_its_connection_and_leaves_the_server_serving() {
    let server = listen(open_router(), SocketOptions::default()).await;

    let mut bad = Conn::connect(server.addr).await.unwrap();
    // A well-formed length over bytes that are not a request at all.
    let junk = b"this is not a frame";
    bad.stream
        .write_all(&(junk.len() as u32).to_be_bytes())
        .await
        .unwrap();
    bad.stream.write_all(junk).await.unwrap();

    let res = bad.recv().await.unwrap().expect("an explanation");
    assert_eq!(res.kind, wire::KIND_CONNECTION_ERROR);
    assert_eq!(res.id, 0, "a connection error answers no request");
    assert_eq!(res.status, 400);
    assert_eq!(body_json(&res)["error"]["type"], "bad_request");
    assert!(
        bad.recv().await.unwrap().is_none(),
        "the connection should close after a frame it could not parse"
    );

    // The server is still a server.
    let mut good = Conn::connect(server.addr).await.unwrap();
    assert_eq!(
        good.call(1, "GET", "/healthz", None, None).await.status,
        200
    );

    server.shutdown().await;
}

#[tokio::test]
async fn a_frame_larger_than_the_limit_is_refused_without_being_read() {
    let server = listen(
        open_router(),
        SocketOptions {
            max_frame_bytes: 4096,
            ..SocketOptions::default()
        },
    )
    .await;

    let mut big = Conn::connect(server.addr).await.unwrap();
    // Claim a gigabyte and send nothing. A server that read first would sit
    // here waiting for a gigabyte that is not coming -- which is the attack,
    // not a corner case.
    big.stream
        .write_all(&1_000_000_000u32.to_be_bytes())
        .await
        .unwrap();

    let res = tokio::time::timeout(Duration::from_secs(5), big.recv())
        .await
        .expect("the limit must be checked before the payload is read")
        .unwrap()
        .expect("an explanation");
    assert_eq!(res.kind, wire::KIND_CONNECTION_ERROR);
    assert_eq!(res.status, 413);
    assert!(
        body_json(&res)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("socket-max-frame-bytes"),
        "the refusal should name the flag that would change it: {:?}",
        body_json(&res)
    );
    assert!(big.recv().await.unwrap().is_none(), "and then it closes");

    // A request inside the limit on a fresh connection is fine.
    let mut ok = Conn::connect(server.addr).await.unwrap();
    assert_eq!(ok.call(1, "GET", "/healthz", None, None).await.status, 200);

    server.shutdown().await;
}

#[tokio::test]
async fn a_bad_method_or_target_refuses_only_that_request() {
    let server = listen(open_router(), SocketOptions::default()).await;
    let mut c = Conn::connect(server.addr).await.unwrap();

    // The frame parsed; what was in it did not. The stream is still
    // trustworthy, so this is one 400 and not a closed connection.
    let res = c.call(1, "GET", "not-a-path", None, None).await;
    assert_eq!(res.status, 400);
    assert_eq!(res.id, 1);
    assert!(
        body_json(&res)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("must be a path"),
        "{:?}",
        body_json(&res)
    );

    let res = c.call(2, "GET", "/healthz", None, None).await;
    assert_eq!(res.status, 200, "the connection survived the bad request");

    server.shutdown().await;
}

// ---------------------------------------------- disconnects and shutdown ---

#[tokio::test]
async fn a_client_that_vanishes_mid_request_holds_its_slot_and_then_releases_it() {
    // One connection allowed, so the slot is observable: while it is held
    // nobody else gets in, and when it is released the next client does.
    let server = listen(
        slow_router(Duration::from_millis(600)),
        SocketOptions {
            max_connections: 1,
            ..SocketOptions::default()
        },
    )
    .await;

    let mut gone = Conn::connect(server.addr).await.unwrap();
    gone.send(1, "GET", "/slow", None, None).await.unwrap();
    // Long enough for the frame to be read and dispatched, nowhere near long
    // enough for it to be finished.
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(gone);

    // The request is still running, so the connection has not ended and its
    // slot is still taken. A transport that detached its request tasks would
    // let this one in.
    let mut early = Conn::connect(server.addr).await.unwrap();
    let res = early
        .recv()
        .await
        .unwrap()
        .expect("a refusal with a reason");
    assert_eq!(res.kind, wire::KIND_CONNECTION_ERROR);
    assert_eq!(res.status, 503);

    // Once the abandoned request finishes, the slot comes back. A transport
    // that leaked the task would never get here.
    let mut later = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut c = Conn::connect(server.addr).await.unwrap();
        c.send(2, "GET", "/fast", None, None).await.unwrap();
        match c.recv().await.unwrap() {
            Some(r) if r.kind == wire::KIND_RESPONSE => {
                later = Some(r);
                break;
            }
            _ => continue,
        }
    }
    assert_eq!(
        later
            .expect("the slot of a vanished client was never released")
            .status,
        200
    );

    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_finishes_what_it_took_refuses_the_rest_and_closes_the_listener() {
    let server = listen(
        slow_router(Duration::from_millis(500)),
        SocketOptions::default(),
    )
    .await;
    let addr = server.addr;

    let mut busy = Conn::connect(addr).await.unwrap();
    busy.send(1, "GET", "/slow", None, None).await.unwrap();
    // An idle connection as well, to see what a client that is not mid-
    // request is told.
    let mut idle = Conn::connect(addr).await.unwrap();
    assert_eq!(idle.call(9, "GET", "/fast", None, None).await.status, 200);

    tokio::time::sleep(Duration::from_millis(100)).await;
    let stopping = tokio::spawn(async move { server.shutdown().await });

    // In-flight finishes.
    let res = tokio::time::timeout(Duration::from_secs(5), busy.recv())
        .await
        .expect("shutdown must not drop a request it had already started")
        .unwrap()
        .expect("the answer to the in-flight request");
    assert_eq!(res.id, 1);
    assert_eq!(res.status, 200);

    // The idle connection is told why it is ending rather than just ending.
    let res = idle.recv().await.unwrap().expect("an explanation");
    assert_eq!(res.kind, wire::KIND_CONNECTION_ERROR);
    assert_eq!(res.status, 503);
    assert!(idle.recv().await.unwrap().is_none());

    tokio::time::timeout(Duration::from_secs(5), stopping)
        .await
        .expect("shutdown must return, not hang on an open connection")
        .unwrap();

    // The listener is gone: nothing new is accepted.
    let after = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr)).await;
    assert!(
        matches!(after, Ok(Err(_))),
        "the port still accepts connections after shutdown returned"
    );
}

#[tokio::test]
async fn the_connection_cap_says_why_rather_than_resetting() {
    let server = listen(
        open_router(),
        SocketOptions {
            max_connections: 1,
            ..SocketOptions::default()
        },
    )
    .await;

    let mut first = Conn::connect(server.addr).await.unwrap();
    assert_eq!(
        first.call(1, "GET", "/healthz", None, None).await.status,
        200
    );

    let mut second = Conn::connect(server.addr).await.unwrap();
    let res = second.recv().await.unwrap().expect("a reason");
    assert_eq!(res.kind, wire::KIND_CONNECTION_ERROR);
    assert_eq!(res.status, 503);
    assert!(
        body_json(&res)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("socket-max-connections"),
        "{:?}",
        body_json(&res)
    );

    // The one that got in is unaffected.
    assert_eq!(
        first.call(2, "GET", "/healthz", None, None).await.status,
        200
    );

    server.shutdown().await;
}

/// A client that sends and never reads fills the connection, and the answer
/// that waits for room kept the process from ever stopping.
#[tokio::test]
async fn a_client_that_stopped_reading_does_not_hold_up_a_shutdown() {
    let big = Router::new().route("/big", get(|| async { "x".repeat(8 << 20) }));
    let opts = SocketOptions {
        close_within: Duration::from_secs(1),
        ..Default::default()
    };
    let server = listen(big, opts).await;
    let mut deaf = Conn::connect(server.addr).await.unwrap();
    for id in 0..20 {
        deaf.send(id, "GET", "/big", None, None).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    tokio::time::timeout(Duration::from_secs(15), server.shutdown())
        .await
        .expect("the shutdown waits for a client that is not reading");
    drop(deaf);
}
