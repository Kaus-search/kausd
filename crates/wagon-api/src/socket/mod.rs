//! A second transport: one connection, many requests.
//!
//! Off unless `--socket-addr` names a port. HTTP keeps its port and its
//! behaviour, and a deployment that does not set the flag runs exactly the
//! code it ran before.
//!
//! # Why this exists
//!
//! Every request to Wagon is an HTTP request today. For a client issuing a few
//! hundred searches a second that is free. For one issuing thousands of small
//! ones, HTTP/1.1's framing and header parsing is a measurable share of the
//! answer. Measured by `examples/socket-vs-http`: about 10 us a request,
//! which is 19% of a 53 us search and 0.3% of a 3 ms one. This transport
//! keeps the connection and drops the framing.
//!
//! Read that as a fixed cost removed rather than a speed-up, because that is
//! what it is. It also means the gain does not grow with concurrency: 32
//! requests in flight measures the same 1.19x as one at a time, so pipelining
//! here buys you one connection instead of a pool, not a second helping of
//! throughput.
//!
//! # What it is not
//!
//! It is not a second API. Every request that arrives here is turned into the
//! same `http::Request` the HTTP listener would have built and handed to the
//! **same `axum::Router`**, layers and all. That is the whole design, and it
//! is deliberate: authentication, authorization, rate limiting, the
//! per-request cost limits, the error envelope, the metrics and the tracing
//! are not reimplemented here, because a transport that reimplements the
//! guard is a transport that will one day disagree with it. The only thing
//! this module decides is what the bytes on the wire look like.
//!
//! The consequence worth stating plainly: a socket client with no credentials
//! gets exactly what an HTTP client with no credentials gets, including the
//! `WWW-Authenticate` challenge, because the refusal is produced by
//! `crate::guard` and this module only re-frames it.
//!
//! # Pipelining
//!
//! A client may have many requests in flight on one connection. Each carries
//! an id and each response carries it back, so responses may arrive in any
//! order.
//!
//! This was the main design question and the answer is not obvious. Strict
//! request/response lockstep would be simpler to implement and simpler to
//! write a client for -- but it caps one connection at one request per round
//! trip, which is what HTTP/1.1 keep-alive already gives you. The whole case
//! for this transport is a client with thousands of small searches a second,
//! and that client cannot get there one round trip at a time. Worse, in
//! lockstep one slow search blocks every cheap one queued behind it, which is
//! head-of-line blocking -- the thing HTTP/2 was built to remove.
//!
//! The cost is that a client must keep a map of id to waiter, and must
//! tolerate replies out of order. That is a dozen lines in any language, and
//! it is paid once by the client author rather than on every request.
//!
//! # Backpressure
//!
//! Two bounds, and neither is a queue that grows.
//!
//! A connection may have `max_inflight_per_connection` requests outstanding.
//! The read loop takes a permit *before* it reads the next frame, so when a
//! client has saturated its allowance the server simply stops reading. The
//! kernel receive window closes, the client's writes block, and the pressure
//! reaches the client without anything on this side holding more work than it
//! said it would.
//!
//! Responses go to the socket through a bounded channel of the same size, so
//! a client that sends requests and never reads the answers blocks its own
//! handlers rather than accumulating responses in this process.
//!
//! `max_connections` bounds the rest. Over it, a connection is accepted only
//! far enough to be told why it is being closed -- a silent reset leaves the
//! client guessing, and the guess is usually "retry immediately".

pub mod wire;

use crate::guard;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use axum::Router;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tower::ServiceExt;
use wire::{WireError, WireRequest};

/// How many requests one connection may have outstanding.
///
/// Not a flag. It is a property of how much work a single client should be
/// able to pin at once, not of a deployment, and the number that matters to
/// an operator -- how many clients -- is `--socket-max-connections`. 256 is
/// far more than enough to keep a pipeline full over a loopback or a
/// datacentre link, and small enough that a thousand connections at their
/// limit is a bounded amount of work rather than an out-of-memory kill.
pub const MAX_INFLIGHT_PER_CONNECTION: usize = 256;

/// Hop-by-hop headers, dropped from a response rather than carried.
///
/// `content-length` in particular would be a second, independently wrong
/// statement of the body's length next to the one in the frame.
const NOT_CARRIED: [&str; 4] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
];

#[derive(Debug, Clone, Copy)]
pub struct SocketOptions {
    pub max_connections: usize,
    pub max_frame_bytes: u32,
    pub max_inflight_per_connection: usize,
    /// How long a connection has to finish once the server is stopping.
    pub close_within: Duration,
}

/// Long enough for any request that is still worth answering, and well inside
/// the two minutes that Kubernetes gives a pod by default in the chart.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(30);

impl Default for SocketOptions {
    fn default() -> Self {
        SocketOptions {
            max_connections: 1024,
            max_frame_bytes: wire::DEFAULT_MAX_FRAME_BYTES,
            max_inflight_per_connection: MAX_INFLIGHT_PER_CONNECTION,
            close_within: CLOSE_WITHIN,
        }
    }
}

/// A running socket listener.
pub struct SocketServer {
    /// What it actually bound, which matters when the port was `0`.
    pub addr: SocketAddr,
    stop: watch::Sender<bool>,
    accepting: JoinHandle<()>,
}

impl SocketServer {
    /// Stop accepting, let in-flight requests finish, close.
    ///
    /// Returns once every connection task has ended, which is once every
    /// request that had been read has been answered and written, or after
    /// [`SocketOptions::close_within`] for those that are not done by then. A request
    /// only partly read when this is called is abandoned -- the client is
    /// told so with a connection-error frame rather than finding out from a
    /// closed socket.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        if let Err(e) = self.accepting.await {
            tracing::error!(error = %e, "the socket listener task failed");
        }
        tracing::info!("socket listener stopped");
    }
}

/// Bind and serve. Returns once the socket is listening.
///
/// `app` is the same router the HTTP listener serves, cloned. Not a second
/// one built from the same state: a second router could be built with a layer
/// missing, and the missing layer would be the guard.
pub async fn spawn_listener(
    addr: &str,
    opts: SocketOptions,
    app: Router,
) -> std::io::Result<SocketServer> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let (stop, stop_rx) = watch::channel(false);

    let accepting = tokio::spawn(accept_loop(listener, opts, app, stop_rx));

    tracing::info!(
        addr = %bound,
        max_connections = opts.max_connections,
        max_frame_bytes = opts.max_frame_bytes,
        "socket transport listening"
    );
    Ok(SocketServer {
        addr: bound,
        stop,
        accepting,
    })
}

async fn accept_loop(
    listener: TcpListener,
    opts: SocketOptions,
    app: Router,
    mut stop: watch::Receiver<bool>,
) {
    let slots = Arc::new(Semaphore::new(opts.max_connections.max(1)));
    let mut live: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            // Shutdown wins over a connection that arrived at the same
            // moment: the point of shutting down is to stop taking work.
            biased;
            _ = stop.changed() => break,
            // Reap finished connections so the set does not grow for the
            // lifetime of the process. Disabled when empty, which is what
            // stops this spinning.
            Some(_) = live.join_next(), if !live.is_empty() => continue,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    // A failed accept is almost always a transient
                    // per-connection error (the peer went away between the
                    // SYN and the accept). Logging and carrying on is right;
                    // exiting the loop would take the listener down for one
                    // bad client.
                    Err(e) => {
                        tracing::warn!(error = %e, "socket accept failed");
                        // Out of file descriptors, the next one fails at once
                        // as well, and this would take a core to say so.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    metrics::counter!("wagon_socket_connections_refused_total").increment(1);
                    tracing::warn!(%peer, cap = opts.max_connections, "socket connection cap reached");
                    tokio::spawn(refuse(stream));
                    continue;
                };
                metrics::counter!("wagon_socket_connections_total").increment(1);
                live.spawn(serve(stream, peer, app.clone(), opts, stop.clone(), slot));
            }
        }
    }

    tracing::info!(
        connections = live.len(),
        "socket listener closing; waiting for in-flight requests"
    );
    // The listener is dropped here, before the wait: new connections are
    // refused by the kernel from this moment, while the ones already open
    // finish what they were asked.
    drop(listener);
    let all = async { while live.join_next().await.is_some() {} };
    // A client that does not read what it asked for never finishes.
    if tokio::time::timeout(opts.close_within, all).await.is_err() {
        tracing::warn!(
            connections = live.len(),
            "socket connections did not finish in time; closing them"
        );
        live.shutdown().await;
    }
}

/// Tell a connection over the cap why it is being closed, then close it.
async fn refuse(mut stream: TcpStream) {
    let frame = wire::encode_connection_error(
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "too_many_requests",
        "this node is already serving as many socket connections as it accepts \
         (--socket-max-connections); try again, or reuse a connection you have",
    );
    let _ = stream.write_all(&frame).await;
    let _ = stream.shutdown().await;
}

/// One connection, start to finish.
async fn serve(
    stream: TcpStream,
    peer: SocketAddr,
    app: Router,
    opts: SocketOptions,
    mut stop: watch::Receiver<bool>,
    _slot: OwnedSemaphorePermit,
) {
    // The same reason it is on the HTTP listener. A request and its answer
    // are each one small write, so Nagle has nothing to coalesce and only
    // waits -- and the wait is resolved by the peer's delayed acknowledgement
    // tens of milliseconds later, on an answer that took three.
    if let Err(e) = stream.set_nodelay(true) {
        tracing::debug!(%peer, error = %e, "could not set TCP_NODELAY on a socket connection");
    }

    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(opts.max_inflight_per_connection.max(1));

    // One writer, so frames never interleave. Two tasks writing to the same
    // socket would eventually split a frame down the middle of a body and
    // the client would resynchronise on garbage.
    // In a set, which stops it if this connection is given up.
    let mut writing = JoinSet::new();
    writing.spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Err(e) = writer.write_all(&frame).await {
                tracing::debug!(error = %e, "socket write failed; the client is gone");
                break;
            }
        }
        // FIN, so a client reading the last frame sees a clean end rather
        // than a reset.
        let _ = writer.shutdown().await;
    });

    let inflight = Arc::new(Semaphore::new(opts.max_inflight_per_connection.max(1)));
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut last: Option<Vec<u8>> = None;

    loop {
        // Finished requests, released. Cheap and non-blocking.
        while tasks.try_join_next().is_some() {}

        // The permit before the read: when a client has saturated its
        // allowance this stops reading, which is the backpressure.
        let permit = tokio::select! {
            biased;
            _ = stop.changed() => {
                last = Some(shutting_down());
                break;
            }
            p = inflight.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };

        let frame = tokio::select! {
            biased;
            _ = stop.changed() => {
                last = Some(shutting_down());
                break;
            }
            f = read_frame(&mut reader, opts.max_frame_bytes) => f,
        };

        let payload = match frame {
            Ok(Some(p)) => p,
            // The client closed. Ordinary.
            Ok(None) => break,
            Err(ReadError::Io(e)) => {
                tracing::debug!(%peer, error = %e, "socket read failed");
                break;
            }
            Err(ReadError::Wire(w)) => {
                last = Some(frame_error(&w));
                break;
            }
        };

        let req = match wire::decode_request(&payload) {
            Ok(r) => r,
            Err(w) => {
                last = Some(frame_error(&w));
                break;
            }
        };

        metrics::counter!("wagon_socket_requests_total").increment(1);
        let app = app.clone();
        let tx = tx.clone();
        tasks.spawn(async move {
            // Held until the answer is handed to the writer, not merely
            // until the handler returns: a response still queued is work
            // this connection has outstanding.
            let _permit = permit;
            let frame = dispatch(app, peer, req).await;
            // A failed send means the client vanished and the writer has
            // stopped. Nothing to do and nothing to log: the disconnect is
            // already logged where it was noticed.
            let _ = tx.send(frame).await;
        });
    }

    // In-flight requests finish. A client that disappeared mid-request ends
    // up here too: its tasks are awaited rather than detached, which is what
    // stops a vanished client leaving a task running against a dropped
    // connection for the rest of the process's life.
    while tasks.join_next().await.is_some() {}

    if let Some(frame) = last {
        let _ = tx.send(frame).await;
    }
    drop(tx);
    writing.join_next().await;

    // The client may still be writing bytes we have refused to read. Closing
    // on top of unread data makes the kernel send a reset, and a reset
    // discards whatever the client had not yet read -- including the error
    // frame explaining why this is happening. Draining first means the
    // explanation arrives.
    drain(reader).await;
}

/// The frame a connection gets when the server is going away.
fn shutting_down() -> Vec<u8> {
    wire::encode_connection_error(
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "internal",
        "this node is shutting down and is not accepting further requests on \
         this connection; requests already sent have been answered",
    )
}

fn frame_error(e: &WireError) -> Vec<u8> {
    let (status, kind) = match e {
        WireError::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, "too_costly"),
        _ => (StatusCode::BAD_REQUEST, "bad_request"),
    };
    metrics::counter!("wagon_socket_frame_errors_total", "status" => status.as_u16().to_string())
        .increment(1);
    tracing::warn!(error = %e, "socket frame refused; closing the connection");
    wire::encode_connection_error(status.as_u16(), kind, &e.to_string())
}

/// Read whatever the client still had to say, so that closing does not reset
/// the connection before it has read our answer. Bounded in both directions:
/// at most a second, and the bytes are discarded as they arrive.
async fn drain(mut reader: tokio::net::tcp::OwnedReadHalf) {
    let mut sink = [0u8; 8192];
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while let Ok(n) = reader.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    })
    .await;
}

enum ReadError {
    Io(std::io::Error),
    Wire(WireError),
}

/// One frame, or `None` at a clean end of stream.
///
/// The size is checked against the limit before the payload is allocated, so
/// a client claiming four gigabytes costs four bytes to refuse rather than
/// four gigabytes to believe.
async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: u32,
) -> Result<Option<Vec<u8>>, ReadError> {
    let mut len = [0u8; 4];
    // The first byte separately, so a connection closed between frames --
    // which is how every well-behaved client ends -- is an end of stream and
    // not an error.
    match reader.read(&mut len[..1]).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(ReadError::Io(e)),
    }
    reader
        .read_exact(&mut len[1..])
        .await
        .map_err(ReadError::Io)?;

    let declared = u32::from_be_bytes(len);
    if declared > max {
        return Err(ReadError::Wire(WireError::TooLarge {
            declared,
            limit: max,
        }));
    }
    let mut payload = vec![0u8; declared as usize];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(ReadError::Io)?;
    Ok(Some(payload))
}

/// Turn one wire request into an `http::Request`, run it through the router,
/// and frame the answer.
async fn dispatch(app: Router, peer: SocketAddr, req: WireRequest) -> Vec<u8> {
    let id = req.id;
    let http = match build(peer, req) {
        Ok(r) => r,
        // A malformed method, target or header is this request's fault and
        // not the connection's: the frame itself was fine, so the stream is
        // still trustworthy and only this id is refused.
        Err(message) => {
            return wire::encode_response(
                wire::KIND_RESPONSE,
                id,
                StatusCode::BAD_REQUEST.as_u16(),
                &[("content-type".to_string(), "application/json".to_string())],
                &serde_json::to_vec(&serde_json::json!({
                    "error": {"type": "bad_request", "message": message}
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            )
        }
    };

    // The router, with every layer on it, exactly as the HTTP listener calls
    // it. `Router`'s error type is `Infallible`, so there is no failure here
    // to handle -- a handler that panics is caught by the task, not by this.
    let response = match app.oneshot(http).await {
        Ok(r) => r,
        Err(e) => match e {},
    };

    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(n, _)| !NOT_CARRIED.contains(&n.as_str()))
        .filter_map(|(n, v)| {
            v.to_str()
                .ok()
                .map(|v| (n.as_str().to_string(), v.to_string()))
        })
        .collect();

    // Every response Wagon produces is already in memory: there is no
    // streaming handler, so there is nothing here to bound that the handlers
    // and the cost limits have not bounded already.
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(error = %e, "a response body could not be read back");
            return wire::encode_response(
                wire::KIND_RESPONSE,
                id,
                StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                &[("content-type".to_string(), "application/json".to_string())],
                br#"{"error":{"type":"internal","message":"the response body could not be read"}}"#,
            );
        }
    };

    wire::encode_response(wire::KIND_RESPONSE, id, status, &headers, &bytes)
}

/// The `http::Request` an HTTP listener would have produced for these bytes.
fn build(peer: SocketAddr, req: WireRequest) -> Result<Request<Body>, String> {
    let method = Method::from_bytes(req.method.as_bytes())
        .map_err(|_| format!("{:?} is not an HTTP method", req.method))?;

    // Absolute-form and authority-form targets are refused: this is not a
    // proxy, and `Host`-dependent routing is not something Wagon does. A
    // target that is not a path is far more likely a client bug than an
    // intention.
    if !req.target.starts_with('/') {
        return Err(format!(
            "the target must be a path beginning with `/`, like \
             /v1/indices/posts/_search; got {:?}",
            req.target
        ));
    }
    let uri: Uri = req
        .target
        .parse()
        .map_err(|e| format!("{:?} is not a valid request target: {e}", req.target))?;

    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in &req.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{name:?} is not a valid header name"))?;
        let value = HeaderValue::from_str(value)
            .map_err(|_| format!("the value of header {name:?} is not a valid header value"))?;
        builder = builder.header(name, value);
    }

    let mut request = builder
        .body(Body::from(req.body))
        .map_err(|e| format!("the request could not be assembled: {e}"))?;

    // The HTTP listener does this with
    // `into_make_service_with_connect_info`. Without it an unauthenticated
    // caller has no address to be rate limited by, and every socket client in
    // the world would share one token bucket -- see `guard::peer_key`.
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    Ok(request)
}

/// Who made this request, for a handler that wants to know. The same type the
/// HTTP path puts in, because it is the same guard that put it there.
pub use guard::Caller as SocketCaller;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_clean_close_between_frames_is_an_end_of_stream_not_an_error() {
        let mut empty: &[u8] = b"";
        let got = read_frame(&mut empty, 1024).await;
        assert!(matches!(got, Ok(None)));
    }

    #[tokio::test]
    async fn a_frame_over_the_limit_is_refused_before_its_payload_is_read() {
        // Four bytes claiming a gigabyte, and nothing after them. If the
        // limit were checked after the read this would hang waiting for a
        // gigabyte that is not coming, which is itself the attack.
        let claim = 1_000_000_000u32.to_be_bytes();
        let mut reader: &[u8] = &claim;
        let got = read_frame(&mut reader, 1024).await;
        assert!(matches!(
            got,
            Err(ReadError::Wire(WireError::TooLarge {
                declared: 1_000_000_000,
                limit: 1024
            }))
        ));
    }

    #[tokio::test]
    async fn a_frame_cut_short_is_an_io_error_rather_than_a_short_payload() {
        let mut bytes = 16u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"only four");
        let mut reader: &[u8] = &bytes;
        let got = read_frame(&mut reader, 1024).await;
        assert!(matches!(got, Err(ReadError::Io(_))));
    }

    #[test]
    fn a_target_that_is_not_a_path_is_refused() {
        let req = WireRequest {
            id: 1,
            method: "GET".into(),
            target: "http://elsewhere/v1/indices".into(),
            headers: vec![],
            body: bytes::Bytes::new(),
        };
        let err = build("127.0.0.1:1".parse().unwrap(), req).unwrap_err();
        assert!(err.contains("must be a path"), "{err}");
    }

    #[test]
    fn a_nonsense_method_is_refused() {
        let req = WireRequest {
            id: 1,
            method: "GET /x".into(),
            target: "/healthz".into(),
            headers: vec![],
            body: bytes::Bytes::new(),
        };
        let err = build("127.0.0.1:1".parse().unwrap(), req).unwrap_err();
        assert!(err.contains("not an HTTP method"), "{err}");
    }

    #[test]
    fn the_peer_address_reaches_the_request() {
        let req = WireRequest {
            id: 1,
            method: "GET".into(),
            target: "/healthz".into(),
            headers: vec![("authorization".into(), "Basic abc".into())],
            body: bytes::Bytes::new(),
        };
        let peer: SocketAddr = "10.1.2.3:4567".parse().unwrap();
        let built = build(peer, req).unwrap();
        let got = built
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .expect("without this an anonymous caller cannot be rate limited");
        assert_eq!(got.0, peer);
        assert_eq!(built.headers()["authorization"], "Basic abc");
    }
}
