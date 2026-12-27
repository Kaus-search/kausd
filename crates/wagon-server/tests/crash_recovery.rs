//! What survives `kill -9`.
//!
//! Wagon answers searches out of Tantivy, but a document is not in Tantivy
//! until that shard commits, and committing is what the commit interval
//! delays. Between the acknowledgement and the commit the only record of a
//! write is the write-ahead log. That gap is the whole reason the log
//! exists, and until now nothing tested it: every other test either lets
//! the process shut down cleanly, or runs the engine in-process where there
//! is no way to take the process away without warning.
//!
//! So these tests start the real binary, write to it, and kill it with
//! SIGKILL -- no flush, no destructor, no shutdown hook -- then start
//! another one on the same directory and ask whether the writes are there.
//!
//! The commit interval is ten minutes, so a commit has certainly not
//! happened. Anything found after the restart came out of the log.
//!
//! # What SIGKILL cannot test, and the one part of it that can be faked
//!
//! SIGKILL takes the process and leaves the page cache, so every byte the
//! server wrote and did not fsync is still handed to the next reader by the
//! kernel. A power cut is the case where that does not happen. No test on one
//! machine can produce one -- `scripts/power-loss-test.py` cuts the virtual
//! power under an Azure VM for exactly that reason, and that is the test these
//! are not a substitute for.
//!
//! One consequence of a power cut *can* be reproduced here, and it is the one
//! that `wagon_index::Durability::OnDemand` introduced: an index directory
//! whose `meta.json` reached the disk and whose segment bytes did not.
//! `the_index_directory_can_be_torn_in_half_and_the_writes_still_come_back`
//! writes that state by hand. It is a faithful stand-in for what a
//! delayed-allocation filesystem leaves behind and nothing more: it says
//! nothing about the write-ahead log's own durability, which is the other half
//! of the claim and the half only real hardware can check.

use serde_json::{json, Value};
use std::io::Write;
use std::process::{Child, Command, Stdio};

/// The binary, not a library handle: a test that calls `shutdown()` is
/// testing shutdown, and this is about what happens when nothing does.
///
/// Returns the port it actually got. The first version of this took a port
/// from a listener it had already closed, which is the usual trick and is
/// a race: between the close and the server's bind, any other test in a
/// parallel run can take it. It passed alone and failed inside
/// `cargo test --all`, which is the worst way for a test to be wrong --
/// green when you are looking at it, red on somebody else's branch.
///
/// Binding `:0` and reading back what the kernel gave has no such window.
fn start(dir: &std::path::Path) -> (Child, u16) {
    start_with(dir, &[])
}

/// The same, with extra flags. Separate because exactly one test needs one
/// and the rest should be reading the plain call.
fn start_with(dir: &std::path::Path, extra: &[&str]) -> (Child, u16) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wagond"))
        .args(extra)
        .args([
            "--data-dir",
            dir.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
            "--engine",
            "tantivy",
            // Every acknowledged write is on the disk before it is
            // acknowledged. Without this the test would be asking a
            // different and much weaker question.
            "--wal-sync",
            "always",
            "--no-cost-limits",
            // Ask for structured logs and read the bound port out of them.
            // The alternative -- binding a port in the test, closing it and
            // passing the number -- races any other test doing the same.
            // The human-readable format is ANSI-coloured, so `addr=` is not
            // even a contiguous substring of it; JSON has no such problem.
            "--log-format",
            "json",
        ])
        // tracing's fmt layer writes to stdout, not stderr. Reading the
        // wrong one here does not fail, it hangs: the test blocks forever
        // on a pipe nothing will ever write to.
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("starting wagond");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut port = None;
    for _ in 0..400 {
        let mut line = String::new();
        if std::io::BufRead::read_line(&mut reader, &mut line).unwrap_or(0) == 0 {
            break;
        }
        // `"addr":"127.0.0.1:54321"`, flattened onto the event by
        // `flatten_event(true)` in the server's own logging setup.
        if let Some(rest) = line.split("\"addr\":\"").nth(1) {
            if let Some(found) = rest.split('"').next() {
                if let Some(p) = found.rsplit(':').next().and_then(|p| p.parse().ok()) {
                    port = Some(p);
                    break;
                }
            }
        }
    }
    // Nothing reads the rest of stdout, and a pipe nobody drains eventually
    // blocks the writer. The server is about to be killed either way, but a
    // test that wedges is worse than one that fails.
    std::thread::spawn(move || {
        use std::io::Read;
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
    });

    let port = port.expect("wagond never printed the address it bound");
    (child, port)
}

fn wait_ready(port: u16) {
    for _ in 0..300 {
        if ureq_get(port, "/v1/indices").is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the server never became ready");
}

fn ureq_get(port: u16, path: &str) -> Option<Value> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut stream, &mut buf).ok()?;
    let body = buf.split("\r\n\r\n").nth(1)?;
    serde_json::from_str(body).ok()
}

fn send(port: u16, method: &str, path: &str, ctype: &str, body: &str) -> (u16, Value) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {ctype}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (status, body)
}

fn create(port: u16, shards: usize) {
    let schema = json!({
        "name": "posts",
        "id_field": "id",
        // Ten minutes. Nothing in this test commits.
        "commit_interval_ms": 600_000,
        "shards": shards,
        "routing_field": "tenant",
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "tenant", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"}
        ]
    });
    let (status, body) = send(
        port,
        "PUT",
        "/v1/indices/posts",
        "application/json",
        &schema.to_string(),
    );
    assert!(
        status == 200 || status == 201,
        "creating the index: {status} {body}"
    );
}

/// Writes `n` documents and returns only once every one is acknowledged.
fn write_acknowledged(port: u16, n: usize) {
    let mut lines = String::new();
    for i in 0..n {
        let op = json!({
            "op": "index",
            "doc": {"id": format!("d{i}"), "tenant": format!("t{}", i % 8),
                    "title": format!("document number {i}")}
        });
        lines.push_str(&op.to_string());
        lines.push('\n');
    }
    let (status, body) = send(
        port,
        "POST",
        "/v1/indices/posts/_bulk",
        "application/x-ndjson",
        &lines,
    );
    assert_eq!(status, 200, "bulk: {body}");
    // A 200 on the batch is not the promise -- each item carries its own.
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), n, "every operation reported");
    for (i, item) in items.iter().enumerate() {
        let s = item["status"].as_u64().unwrap_or(0);
        assert!(
            (200..300).contains(&s),
            "document {i} was not acknowledged: {item}"
        );
    }
}

fn count(port: u16) -> u64 {
    let (status, body) = send(
        port,
        "POST",
        "/v1/indices/posts/_search",
        "application/json",
        &json!({"index": "posts", "query": {"type": "match_all"}, "size": 0}).to_string(),
    );
    assert_eq!(status, 200, "search after the restart: {body}");
    body["total"]
        .as_u64()
        .or_else(|| body["hits"]["total"]["value"].as_u64())
        .unwrap_or_else(|| panic!("no total in {body}"))
}

/// SIGKILL. Not `terminate`, which a process may catch and tidy up after.
fn kill_hard(mut child: Child) {
    child.kill().expect("SIGKILL");
    child.wait().expect("reaping");
}

#[test]
fn every_acknowledged_write_survives_losing_the_process() {
    let dir = tempfile::tempdir().unwrap();

    let (server, port) = start(dir.path());
    wait_ready(port);
    create(port, 4);
    write_acknowledged(port, 500);
    // Nothing has committed: the interval is ten minutes away and no
    // refresh was asked for. The documents exist only in the log.
    kill_hard(server);

    let (server2, port2) = start(dir.path());
    wait_ready(port2);
    let found = count(port2);
    kill_hard(server2);

    assert_eq!(
        found, 500,
        "every acknowledged document should have come back out of the log"
    );
}

/// Every file under a directory named `index` that holds a `meta.json`,
/// truncated to nothing, with `meta.json` itself left alone.
///
/// That is what an unsynced Tantivy commit can leave after a power cut: the
/// rename of `meta.json` is a metadata operation and lands, while the segment
/// bytes sat in the page cache and did not. The result names files that are
/// there and empty, which Tantivy cannot read and could not distinguish from
/// an index that is genuinely empty if it could.
///
/// Returns how many files it tore, because a test that tears nothing passes
/// for the wrong reason.
fn tear_index_directories(root: &std::path::Path) -> usize {
    let mut torn = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
        let is_index = dir.file_name().and_then(|n| n.to_str()) == Some("index")
            && files.iter().any(|p| p.ends_with("meta.json"));
        if !is_index {
            continue;
        }
        for path in files {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name == "meta.json" || name.starts_with('.') {
                continue;
            }
            std::fs::write(&path, b"").expect("truncating a segment file");
            torn += 1;
        }
    }
    torn
}

fn refresh(port: u16) {
    let (status, body) = send(
        port,
        "POST",
        "/v1/indices/posts/_refresh",
        "application/json",
        "{}",
    );
    assert!((200..300).contains(&status), "refresh: {status} {body}");
}

/// The power-cut consequence that can be written by hand: a committed index
/// directory whose segments are gone.
///
/// Without the `.unsynced` marker and the discard it drives, the restarted
/// server hands Tantivy a directory it cannot open, and the node does not come
/// up at all -- which is strictly worse than being a second behind. With them
/// the directory is thrown away and the log puts every acknowledged document
/// back.
#[test]
fn the_index_directory_can_be_torn_in_half_and_the_writes_still_come_back() {
    let dir = tempfile::tempdir().unwrap();

    // `on-demand` explicitly, because it is not the default: this test is
    // about the state that policy can leave behind, so asking for the
    // default would make it pass by testing nothing.
    let on_demand: &[&str] = &["--index-sync", "on-demand"];
    let (server, port) = start_with(dir.path(), on_demand);
    wait_ready(port);
    create(port, 4);
    write_acknowledged(port, 500);
    // A commit, so that there are segment files to tear. Without it the
    // documents live only in the log, which is the case the other tests
    // cover and which tearing an empty directory would not exercise.
    refresh(port);
    assert_eq!(
        count(port),
        500,
        "the refresh should have made them visible"
    );
    kill_hard(server);

    let torn = tear_index_directories(dir.path());
    assert!(
        torn > 0,
        "no segment files were torn, so this proves nothing"
    );

    let (server2, port2) = start_with(dir.path(), on_demand);
    wait_ready(port2);
    let found = count(port2);
    kill_hard(server2);

    assert_eq!(
        found, 500,
        "{torn} segment files were lost and the log did not put them back"
    );
}

#[test]
fn the_same_holds_when_the_writes_are_spread_over_many_shards() {
    // Sixteen shards share one log per node, and each shard's writer keeps
    // its own position in it. Replaying has to put every record back into
    // the one shard it belongs to -- a replay that gave a record to the
    // wrong writer, or skipped a writer's records as another's, would show
    // up here and nowhere else.
    let dir = tempfile::tempdir().unwrap();

    let (server, port) = start(dir.path());
    wait_ready(port);
    create(port, 16);
    write_acknowledged(port, 500);
    kill_hard(server);

    let (server2, port2) = start(dir.path());
    wait_ready(port2);
    let found = count(port2);
    kill_hard(server2);

    assert_eq!(found, 500, "no record was lost or given to the wrong shard");
}
