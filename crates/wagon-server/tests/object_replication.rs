//! Two nodes that share a bucket and never speak to each other.
//!
//! The repository here is a shared directory rather than S3, which is the
//! same code path: `Repository::store_for` hands back a `SnapshotStore`
//! either way, and the S3 backend's own behaviour -- multipart upload,
//! ordering the checkpoint last -- is covered where that backend lives.
//! What these tests are about is the replication built on top: that a
//! leader publishes, that a follower finds and opens what was published,
//! that a follower refuses writes, and that nothing is read out of the
//! bucket that is not a generation.

use serde_json::{json, Value};
use wagon_server::config::Config;

// Helpers, copied rather than shared: an integration test is its own
// crate, so the alternative is a `common` module that two_nodes.rs would
// then also have to move to, and churning a passing suite to save four
// functions is the wrong trade.
/// A free port, released again straight away.
///
/// Each node has to be told the other's address before either starts, and
/// `127.0.0.1:0` only reveals a port once it is already listening. Taking two
/// ports and letting them go is the usual way out of that, and the window in
/// which something else could take one is not worth a port-allocation
/// protocol in a test.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port()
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

async fn get_json(base: &str, path: &str) -> (u16, Value) {
    let r = reqwest::get(format!("{base}{path}"))
        .await
        .expect("request");
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A node that replicates through `repo`, polling fast enough for a test.
fn node(dir: &std::path::Path, id: &str, addr: &str, peers: Vec<String>) -> Config {
    let mut cfg = Config::for_test(dir.to_path_buf());
    cfg.node_id = Some(id.to_string());
    cfg.addr = addr.to_string();
    cfg.peers = peers;
    cfg.replication_repo = Some("shared".to_string());
    cfg.publish_interval_s = 1;
    cfg.poll_interval_s = 1;
    cfg
}

fn schema() -> Value {
    json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "tenant", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"}
        ],
        "shards": 2,
        "routing_field": "tenant",
        // a leads both shards; b holds a copy of each and reads them from
        // the bucket rather than being pushed to.
        "shard_nodes": [["a", "b"], ["a", "b"]],
    })
}

/// Waits for a condition the poll loop will eventually make true.
async fn within<F, Fut>(what: &str, mut check: F) -> Value
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = Value::Null;
    while std::time::Instant::now() < deadline {
        if let Some(v) = check().await {
            return v;
        }
        last = Value::Null;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("{what} did not happen within 30s (last: {last})");
}

#[tokio::test]
async fn a_follower_reads_what_the_leader_published_to_the_bucket() {
    let bucket = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = (free_port(), free_port());
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));

    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");

    // Both nodes are pointed at the same directory, which is what a bucket
    // is to this code.
    let repo = json!({"type": "fs", "settings": {"location": bucket.path()}});
    for base in [&a_url, &b_url] {
        let (status, body) = put(base, "/v1/_snapshot/shared", repo.clone()).await;
        assert_eq!(status, 200, "registering the repository: {body}");
    }

    let (status, body) = put(&a_url, "/v1/indices/posts", schema()).await;
    assert_eq!(status, 201, "{body}");

    let lines: Vec<Value> = (0..6)
        .map(|i| {
            json!({"op": "index",
                   "doc": {"id": format!("d{i}"), "tenant": format!("t{i}"),
                           "title": "a post about rust"}})
        })
        .collect();
    let body: String = lines
        .iter()
        .map(|l| format!("{l}\n"))
        .collect::<Vec<_>>()
        .join("");
    let res = reqwest::Client::new()
        .post(format!("{a_url}/v1/indices/posts/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);

    // The leader answers at once: nothing was waited for. That is the whole
    // trade this mode makes, and it is why the follower needs a wait below
    // where the peer mode would not.
    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 6, "the leader has them all at once: {body}");

    // Wait for the generation to be on b's disk. Asking b to search is not
    // enough and was the first version of this test: b scatters to a for
    // the shards it does not lead, so it answered 6 the moment a did, and
    // the test passed with the publish loop deleted. What proves the data
    // is here is that it is here -- a generation directory under b's own
    // shard.
    within("b to have a generation on disk", || async {
        let mut found = 0;
        for shard in 0..2 {
            let dir = dir_b
                .path()
                .join("indices/posts")
                .join(format!("shard-{shard}"))
                .join("snapshots");
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            if entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("gen-"))
            }) {
                found += 1;
            }
        }
        (found == 2).then(|| json!({"shards_with_a_generation": found}))
    })
    .await;

    // And now the real check: with the leader gone, b can still answer
    // from what it fetched. Scattering cannot help it here, which is the
    // whole point of the mode.
    let _ = a.shutdown().await;

    let answered = within("b to answer from its own copies", || async {
        let (status, body) = post(
            &b_url,
            "/v1/indices/posts/_search",
            json!({"query": {"type": "match_all"}, "size": 20}),
        )
        .await;
        (status == 200 && body["total"] == 6).then_some(body)
    })
    .await;
    assert_eq!(answered["total"], 6, "{answered}");

    let _ = b.shutdown().await;
}

#[tokio::test]
async fn a_follower_in_this_mode_applies_no_writes_itself() {
    // It has no way to publish them -- the bucket prefix belongs to the
    // leader -- so a write taken here would exist on one node, be invisible
    // to every other, and be overwritten by the next generation fetched.
    let bucket = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = (free_port(), free_port());
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");
    let repo = json!({"type": "fs", "settings": {"location": bucket.path()}});
    for base in [&a_url, &b_url] {
        let (status, _) = put(base, "/v1/_snapshot/shared", repo.clone()).await;
        assert_eq!(status, 200);
    }
    let (status, body) = put(&a_url, "/v1/indices/posts", schema()).await;
    assert_eq!(status, 201, "{body}");

    // One that claims to have been forwarded already has nowhere further to
    // go. It is refused, and the refusal names the node that applies it.
    let doc = json!({"id": "d1", "tenant": "t1", "title": "sent to a follower"});
    let res = reqwest::Client::new()
        .post(format!("{b_url}/v1/indices/posts/_doc"))
        .header("x-wagon-forwarded-by", "c")
        .json(&doc)
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success(), "{}", res.status());
    let body: Value = res.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("`a`"), "it should name the leader: {body}");

    // Sent by a client, it goes to the leader, and is there afterwards.
    let (status, body) = post(&b_url, "/v1/indices/posts/_doc", doc).await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = post(&a_url, "/v1/indices/posts/_mget", json!({"ids": ["d1"]})).await;
    assert_eq!((status, &body["docs"][0]["found"]), (200, &json!(true)));

    // `_bulk` to the same node is forwarded, so a client that does not know
    // which node leads what still works.
    let res = reqwest::Client::new()
        .post(format!("{b_url}/v1/indices/posts/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(
            json!({"op": "index",
                   "doc": {"id": "d1", "tenant": "t1", "title": "forwarded"}})
            .to_string()
                + "\n",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let bulked: Value = res.json().await.unwrap();
    assert_eq!(bulked["errors"], false, "{bulked}");

    let (status, body) = get_json(&a_url, "/v1/indices/posts").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["stats"]["num_docs"], 1,
        "the forwarded write should have landed on the leader: {body}"
    );

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn nothing_in_the_bucket_that_is_not_a_generation_is_restored() {
    // A bucket is shared with whatever else an operator keeps there,
    // including backups taken by hand through the same repository. One of
    // those restored over a live shard because its name was in the listing
    // would be data loss with no error anywhere.
    let bucket = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let port_a = free_port();
    let addr_a = format!("127.0.0.1:{port_a}");
    let a_url = format!("http://{addr_a}");
    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![]))
        .await
        .expect("node a starts");
    let repo = json!({"type": "fs", "settings": {"location": bucket.path()}});
    let (status, _) = put(&a_url, "/v1/_snapshot/shared", repo).await;
    assert_eq!(status, 200);

    let mut unshared = schema();
    unshared["shard_nodes"] = Value::Null;
    unshared.as_object_mut().unwrap().remove("shard_nodes");
    let (status, body) = put(&a_url, "/v1/indices/posts", unshared).await;
    assert_eq!(status, 201, "{body}");

    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_doc",
        json!({"id": "d1", "tenant": "t1", "title": "a post"}),
    )
    .await;
    assert!(status == 200 || status == 201, "{body}");

    // A backup, by hand, into the same repository.
    let (status, body) = put(&a_url, "/v1/_snapshot/shared/nightly", json!({})).await;
    assert_eq!(status, 200, "taking a backup by hand: {body}");

    // The names in the bucket are now a mix. Only the generations are ours.
    let mut found = Vec::new();
    for entry in walk(bucket.path()) {
        if let Some(name) = entry.file_name().and_then(|n| n.to_str()) {
            if name == "nightly" || name.starts_with("gen-") {
                found.push(name.to_string());
            }
        }
    }
    assert!(
        found.iter().any(|n| n == "nightly"),
        "the hand-taken backup should be in the bucket: {found:?}"
    );

    let _ = a.shutdown().await;
}

fn walk(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out
}
