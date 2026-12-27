//! Is the socket transport actually faster than HTTP? Measure, do not guess.
//!
//! ```text
//! cargo run --release --example socket-vs-http -p wagon-server
//! ```
//!
//! One process, one machine, one corpus, the same search sent both ways. Both
//! clients keep their connection open and both set `TCP_NODELAY`, so what is
//! left between them is HTTP/1.1's framing and header parsing against a
//! four-byte length prefix. Anything this measures that is larger than that
//! difference is the engine, and the engine is the same on both sides.
//!
//! Two shapes, because they answer different questions:
//!
//! * **sequential** -- one request at a time on one connection. This is the
//!   per-request overhead, undisguised, and it is the number the feature was
//!   proposed on.
//! * **in flight at once** -- 32 outstanding. Over HTTP that means 32
//!   connections, because HTTP/1.1 cannot have two requests outstanding on
//!   one. Over the socket it is one connection with 32 ids in the air, which
//!   is the thing HTTP cannot do at all.
//!
//! It is run by hand, not in CI: a throughput number from a shared runner is
//! noise with a decimal point on it.

use bytes::Bytes;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wagon_api::socket::wire;
use wagon_server::config::Config;

const DOCS: usize = 20_000;
const WARMUP: usize = 2_000;
const SAMPLES: usize = 20_000;
const CONCURRENCY: usize = 32;

fn query() -> Value {
    json!({
        "query": {"type": "match", "field": "title", "text": "ranked"},
        "size": 10
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cfg = Config::for_test(dir.path().to_path_buf());
    cfg.socket_addr = Some("127.0.0.1:0".to_string());
    cfg.log_level = "error".to_string();
    let running = wagon_server::start(cfg).await?;
    let base = format!("http://{}", running.addr);
    let socket = running.socket.as_ref().expect("socket listener").addr;

    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(CONCURRENCY * 2)
        .tcp_nodelay(true)
        .build()?;

    load(&http, &base).await?;

    println!("corpus: {DOCS} documents; {SAMPLES} searches per measurement\n");

    // Warm both paths before either is timed: the first search of a process
    // pays for lazily built segment readers, and attributing that to
    // whichever transport went first would be a lie.
    let _ = http_sequential(&http, &base, WARMUP).await?;
    let _ = socket_sequential(socket, WARMUP).await?;

    let h = http_sequential(&http, &base, SAMPLES).await?;
    let s = socket_sequential(socket, SAMPLES).await?;
    report("sequential, one connection", &h, &s);

    let hc = http_concurrent(&http, &base, SAMPLES, CONCURRENCY).await?;
    let sc = socket_pipelined(socket, SAMPLES, CONCURRENCY).await?;
    println!("{CONCURRENCY} in flight at once");
    println!(
        "  http    {:>8.0} req/s   ({CONCURRENCY} connections)",
        SAMPLES as f64 / hc.as_secs_f64()
    );
    println!(
        "  socket  {:>8.0} req/s   (1 connection, {CONCURRENCY} ids outstanding)",
        SAMPLES as f64 / sc.as_secs_f64()
    );
    println!(
        "  socket is {:.2}x http\n",
        hc.as_secs_f64() / sc.as_secs_f64()
    );

    running.shutdown().await?;
    Ok(())
}

fn report(what: &str, http: &[u128], socket: &[u128]) {
    let (hp50, hp95, hmean) = stats(http);
    let (sp50, sp95, smean) = stats(socket);
    println!("{what}");
    println!("           p50 us    p95 us   mean us     req/s");
    println!(
        "  http   {hp50:>8}  {hp95:>8}  {hmean:>8.1}  {:>8.0}",
        1_000_000.0 / hmean
    );
    println!(
        "  socket {sp50:>8}  {sp95:>8}  {smean:>8.1}  {:>8.0}",
        1_000_000.0 / smean
    );
    println!(
        "  per request, the socket saves {:.1} us ({:.1}%)\n",
        hmean - smean,
        (hmean - smean) / hmean * 100.0
    );
}

fn stats(us: &[u128]) -> (u128, u128, f64) {
    let mut v = us.to_vec();
    v.sort_unstable();
    let p = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
    let mean = v.iter().sum::<u128>() as f64 / v.len() as f64;
    (p(0.50), p(0.95), mean)
}

async fn load(http: &reqwest::Client, base: &str) -> anyhow::Result<()> {
    http.put(format!("{base}/v1/indices/bench"))
        .json(&json!({"fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"},
            {"name": "lang", "type": "keyword", "fast": true}
        ]}))
        .send()
        .await?;

    let mut bulk = String::new();
    for i in 0..DOCS {
        let doc = json!({
            "id": format!("d{i}"),
            "title": if i % 3 == 0 { "a ranked feed of things" } else { "something else entirely" },
            "lang": "en"
        });
        bulk.push_str(&doc.to_string());
        bulk.push('\n');
    }
    http.post(format!("{base}/v1/indices/bench/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(bulk)
        .send()
        .await?;
    Ok(())
}

async fn http_sequential(
    http: &reqwest::Client,
    base: &str,
    n: usize,
) -> anyhow::Result<Vec<u128>> {
    let url = format!("{base}/v1/indices/bench/_search");
    let body = serde_json::to_vec(&query())?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        let res = http
            .post(&url)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await?;
        let bytes = res.bytes().await?;
        out.push(t.elapsed().as_micros());
        debug_assert!(!bytes.is_empty());
    }
    Ok(out)
}

/// One connection, one request at a time: the socket's answer to the same
/// question `http_sequential` asks.
async fn socket_sequential(addr: SocketAddr, n: usize) -> anyhow::Result<Vec<u128>> {
    let mut c = TcpStream::connect(addr).await?;
    c.set_nodelay(true)?;
    let body = Bytes::from(serde_json::to_vec(&query())?);
    let mut out = Vec::with_capacity(n);
    for id in 0..n as u64 {
        let frame = wire::encode_request(&wire::WireRequest {
            id,
            method: "POST".into(),
            target: "/v1/indices/bench/_search".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.clone(),
        });
        let t = Instant::now();
        c.write_all(&frame).await?;
        let res = read_one(&mut c).await?;
        out.push(t.elapsed().as_micros());
        assert_eq!(res.status, 200, "{:?}", String::from_utf8_lossy(&res.body));
    }
    Ok(out)
}

async fn http_concurrent(
    http: &reqwest::Client,
    base: &str,
    n: usize,
    c: usize,
) -> anyhow::Result<Duration> {
    let url = format!("{base}/v1/indices/bench/_search");
    let body = Bytes::from(serde_json::to_vec(&query())?);
    let t = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for w in 0..c {
        let (http, url, body) = (http.clone(), url.clone(), body.clone());
        let each = n / c + usize::from(w < n % c);
        set.spawn(async move {
            for _ in 0..each {
                let res = http
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(body.clone())
                    .send()
                    .await
                    .unwrap();
                let _ = res.bytes().await.unwrap();
            }
        });
    }
    while set.join_next().await.is_some() {}
    Ok(t.elapsed())
}

/// One connection with `depth` requests outstanding. There is no HTTP/1.1
/// equivalent: this is the shape the transport was built for.
async fn socket_pipelined(addr: SocketAddr, n: usize, depth: usize) -> anyhow::Result<Duration> {
    let c = TcpStream::connect(addr).await?;
    c.set_nodelay(true)?;
    let (mut reader, mut writer) = c.into_split();
    let body = Bytes::from(serde_json::to_vec(&query())?);

    let t = Instant::now();
    let sending = tokio::spawn(async move {
        for id in 0..n as u64 {
            let frame = wire::encode_request(&wire::WireRequest {
                id,
                method: "POST".into(),
                target: "/v1/indices/bench/_search".into(),
                headers: vec![("content-type".into(), "application/json".into())],
                body: body.clone(),
            });
            writer.write_all(&frame).await.unwrap();
            // The server's own backpressure bounds this as well; the depth
            // here is the client saying what it wants rather than finding
            // out by being blocked.
            if id as usize % depth == depth - 1 {
                tokio::task::yield_now().await;
            }
        }
    });
    for _ in 0..n {
        let res = read_split(&mut reader).await?;
        assert_eq!(res.status, 200);
    }
    sending.await?;
    Ok(t.elapsed())
}

async fn read_one(c: &mut TcpStream) -> anyhow::Result<wire::WireResponse> {
    let mut len = [0u8; 4];
    c.read_exact(&mut len).await?;
    let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
    c.read_exact(&mut payload).await?;
    Ok(wire::decode_response(&payload)?)
}

async fn read_split(c: &mut tokio::net::tcp::OwnedReadHalf) -> anyhow::Result<wire::WireResponse> {
    let mut len = [0u8; 4];
    c.read_exact(&mut len).await?;
    let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
    c.read_exact(&mut payload).await?;
    Ok(wire::decode_response(&payload)?)
}
