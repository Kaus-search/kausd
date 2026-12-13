//! Two nodes, one index, shards split between them.
//!
//! Everything else about placement is tested inside the engine, where no
//! sockets are involved. This is the part that can only be shown with two
//! real servers: that a request arriving at the node which cannot answer it
//! reaches the one that can, and that the caller cannot tell the difference.

use kaus_server::config::Config;
use serde_json::{json, Value};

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

async fn bulk(base: &str, index: &str, lines: &[Value]) -> (u16, Value) {
    let body: String = lines
        .iter()
        .map(|l| format!("{l}\n"))
        .collect::<Vec<_>>()
        .concat();
    let res = reqwest::Client::new()
        .post(format!("{base}/v1/indices/{index}/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

fn schema(nodes: [&str; 4]) -> Value {
    json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "tenant", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"}
        ],
        "shards": 4,
        "routing_field": "tenant",
        "shard_nodes": nodes,
    })
}

fn node(dir: &std::path::Path, id: &str, addr: &str, peers: Vec<String>) -> Config {
    let mut cfg = Config::for_test(dir.to_path_buf());
    cfg.node_id = Some(id.to_string());
    cfg.addr = addr.to_string();
    cfg.peers = peers;
    cfg
}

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

/// Which tenant lands on which node, worked out the way the engine does.
fn tenants_by_node(nodes: [&str; 4]) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut by: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for t in 0..8 {
        let tenant = format!("t{t}");
        // FNV-1a, as `IndexSchema::shard_of` computes it.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in tenant.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
        let shard = (hash % 4) as usize;
        by.entry(nodes[shard].to_string()).or_default().push(tenant);
    }
    by
}

#[tokio::test]
async fn a_request_reaches_the_node_that_holds_its_shard() {
    let nodes = ["a", "a", "b", "b"];
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();

    // Both addresses are decided before either node starts, because each has
    // to be told where the other is.
    let (port_a, port_b) = (free_port(), free_port());
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));

    let a = kaus_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = kaus_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");

    // The same index on both, with the same placement: it is the schema that
    // makes them agree, so each is told the same one.
    for base in [&a_url, &b_url] {
        let (status, body) = put(base, "/v1/indices/posts", schema(nodes)).await;
        assert_eq!(status, 201, "creating the index on {base}: {body}");
    }

    let by_node = tenants_by_node(nodes);
    let on_a = by_node.get("a").cloned().unwrap_or_default();
    let on_b = by_node.get("b").cloned().unwrap_or_default();
    assert!(
        !on_a.is_empty() && !on_b.is_empty(),
        "the placement should put tenants on both nodes, or this proves nothing"
    );

    // Write everything through node a, including the documents that belong
    // to b. Node a has to split the batch and send b its share.
    let placed: Vec<(String, String)> = on_a
        .iter()
        .chain(on_b.iter())
        .enumerate()
        .map(|(n, tenant)| (format!("d{n}"), tenant.clone()))
        .collect();
    let lines: Vec<Value> = placed
        .iter()
        .map(|(id, tenant)| {
            json!({
                "op": "index",
                "doc": {"id": id, "tenant": tenant, "title": "hello world"}
            })
        })
        .collect();
    let (status, body) = bulk(&a_url, "posts", &lines).await;
    assert_eq!(status, 200, "bulk through node a: {body}");
    assert_eq!(
        body["errors"], false,
        "every document should have been written somewhere: {body}"
    );
    assert_eq!(
        body["items"].as_array().unwrap().len(),
        lines.len(),
        "one item per document, in the caller's order: {body}"
    );

    // Give both nodes a moment to make their writes searchable.
    for base in [&a_url, &b_url] {
        let _ = post(base, "/v1/indices/posts/_refresh", json!({})).await;
    }

    // Every document is findable from either node, whichever holds it.
    //
    // A routed search narrows to a shard and not to a tenant, and two
    // tenants can hash to one shard, so the test is that the document is
    // among the hits rather than that it is the only one.
    for (id, tenant) in &placed {
        for base in [&a_url, &b_url] {
            let (status, body) = post(
                base,
                &format!("/v1/indices/posts/_search?routing={tenant}"),
                json!({"query": {"type": "match", "field": "title", "text": "world"}}),
            )
            .await;
            assert_eq!(status, 200, "searching {tenant} via {base}: {body}");
            let found = body["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["id"] == id.as_str());
            assert!(
                found,
                "{id} (tenant {tenant}) should be found through {base}, wherever it \
                 lives: {body}"
            );
        }
    }

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn a_search_without_a_routing_key_says_it_cannot_be_answered() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = (free_port(), free_port());
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
    let a = kaus_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = kaus_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");

    let (status, _) = put(&a_url, "/v1/indices/posts", schema(["a", "a", "b", "b"])).await;
    assert_eq!(status, 201);

    // There is no one node to ask, and answering from a's two shards would
    // be half the index reported as the whole of it.
    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("every shard"),
        "the refusal should explain why, got: {message}"
    );

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}
