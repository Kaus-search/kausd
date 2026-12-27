//! The socket transport as `wagond` actually wires it: real config, real
//! engine, real recovery, both listeners up at once.
//!
//! `crates/wagon-api/tests/socket.rs` tests the transport itself against the
//! in-memory engine. This tests the thing that file cannot: that the flag
//! reaches a listener, that the two transports serve the same data, and that
//! the server's own shutdown takes the socket down with it.

use serde_json::{json, Value};
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wagon_server::config::Config;

use wagon_api::socket::wire;

async fn call(stream: &mut TcpStream, id: u64, method: &str, target: &str, body: Value) -> Value {
    let req = wire::WireRequest {
        id,
        method: method.to_string(),
        target: target.to_string(),
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: if body.is_null() {
            bytes::Bytes::new()
        } else {
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap())
        },
    };
    stream.write_all(&wire::encode_request(&req)).await.unwrap();

    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await.unwrap();
    let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut payload).await.unwrap();
    let res = wire::decode_response(&payload).unwrap();
    assert_eq!(res.id, id);
    json!({"status": res.status, "body": serde_json::from_slice::<Value>(&res.body).unwrap_or(Value::Null)})
}

#[tokio::test]
async fn both_transports_serve_the_same_node() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path().to_path_buf());
    cfg.socket_addr = Some("127.0.0.1:0".to_string());
    cfg.check().unwrap();

    let running = wagon_server::start(cfg).await.expect("server starts");
    let http = format!("http://{}", running.addr);
    let socket: SocketAddr = running
        .socket
        .as_ref()
        .expect("--socket-addr was set, so there is a socket listener")
        .addr;
    assert_ne!(socket.port(), running.addr.port());

    let mut c = TcpStream::connect(socket).await.unwrap();

    // Create and write over the socket.
    let res = call(
        &mut c,
        1,
        "PUT",
        "/v1/indices/posts",
        json!({"fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"}
        ]}),
    )
    .await;
    assert_eq!(res["status"], 201, "{res}");

    let res = call(
        &mut c,
        2,
        "POST",
        "/v1/indices/posts/_doc?refresh=true",
        json!({"id": "a", "title": "written over a socket"}),
    )
    .await;
    assert_eq!(res["status"], 201, "{res}");

    // Read it back over HTTP. One node, two doors.
    let over_http: Value = reqwest::Client::new()
        .post(format!("{http}/v1/indices/posts/_search"))
        .json(&json!({"query": {"type": "match", "field": "title", "text": "socket"}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(over_http["total"], 1, "{over_http}");

    // And the search over the socket agrees.
    let res = call(
        &mut c,
        3,
        "POST",
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match", "field": "title", "text": "socket"}}),
    )
    .await;
    assert_eq!(res["status"], 200, "{res}");
    assert_eq!(res["body"]["total"], 1, "{res}");

    // The server's own shutdown closes the socket listener too: without it
    // the process would not exit, because the listener task would still be
    // accepting.
    running.shutdown().await.unwrap();
    assert!(
        TcpStream::connect(socket).await.is_err(),
        "the socket port still accepts after the server shut down"
    );
}

#[tokio::test]
async fn nothing_listens_on_a_socket_nobody_asked_for() {
    // The promise the flag makes: unset, this is the server it always was.
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::for_test(dir.path().to_path_buf());
    assert_eq!(cfg.socket_addr, None);

    let running = wagon_server::start(cfg).await.expect("server starts");
    assert!(running.socket.is_none());
    let (status, _) = {
        let res = reqwest::get(format!("http://{}/readyz", running.addr))
            .await
            .unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    };
    assert_eq!(status, 200);
    running.shutdown().await.unwrap();
}
