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

/// Two nodes that know about each other, with `posts` created on both.
///
/// The schema is what makes them agree on placement, so each is given the
/// same one -- there is no cluster state service here, and deliberately: a
/// node's placement comes from the index it was told about.
struct Cluster {
    a_url: String,
    b_url: String,
    a: kaus_server::Running,
    b: kaus_server::Running,
    by_node: std::collections::BTreeMap<String, Vec<String>>,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Cluster {
    async fn start(nodes: [&str; 4]) -> Cluster {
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
        for base in [&a_url, &b_url] {
            let (status, body) = put(base, "/v1/indices/posts", schema(nodes)).await;
            assert_eq!(status, 201, "creating the index on {base}: {body}");
        }
        let by_node = tenants_by_node(nodes);
        assert!(
            by_node.len() == 2 && by_node.values().all(|v| !v.is_empty()),
            "these tests prove nothing unless both nodes hold documents: {by_node:?}"
        );
        Cluster {
            a_url,
            b_url,
            a,
            b,
            by_node,
            _dirs: (dir_a, dir_b),
        }
    }

    fn url_of(&self, node: &str) -> &str {
        if node == "a" {
            &self.a_url
        } else {
            &self.b_url
        }
    }

    /// One document per tenant, written to the node that holds its shard.
    async fn fill(&self, title: impl Fn(&str, usize) -> String) {
        for (owner, tenants) in &self.by_node {
            let lines: Vec<Value> = tenants
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    json!({
                        "op": "index",
                        "doc": {"id": t, "tenant": t, "title": title(owner, i)}
                    })
                })
                .collect();
            let (status, body) = bulk(self.url_of(owner), "posts", &lines).await;
            assert_eq!(status, 200, "writing {owner}'s tenants: {body}");
            // A bulk request answers 200 with a result per item, so the
            // status alone says nothing about whether anything was written.
            assert_eq!(body["errors"], false, "writing {owner}'s tenants: {body}");
        }
    }

    async fn stop(self) {
        let _ = self.a.shutdown().await;
        let _ = self.b.shutdown().await;
    }
}

#[tokio::test]
async fn a_search_without_a_routing_key_asks_every_node_and_merges() {
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    c.fill(|_, _| "a post about rust".to_string()).await;

    // Eight documents across two nodes. Either node asked must report all
    // eight, not the half it holds.
    for who in ["a", "b"] {
        let (status, body) = post(
            c.url_of(who),
            "/v1/indices/posts/_search",
            json!({"query": {"type": "match_all"}, "size": 20}),
        )
        .await;
        assert_eq!(status, 200, "asking {who}: {body}");
        assert_eq!(
            body["total"], 8,
            "node {who} answered from the shards it happens to hold: {body}"
        );
        assert_eq!(body["hits"].as_array().expect("hits").len(), 8);
    }
    c.stop().await;
}

#[tokio::test]
async fn every_node_scores_against_the_whole_clusters_statistics() {
    // The point of the extra round trip. `rust` is made common on one node
    // and rare on the other: with per-shard statistics the two nodes compute
    // different idf for it, and the merged order is decided by which shard a
    // document landed on rather than by the document. With the cluster's
    // statistics both compute the same idf, so identical text scores
    // identically wherever it lives.
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    c.fill(|owner, i| {
        if owner == "a" || i == 0 {
            "rust rust rust".to_string()
        } else {
            "something else entirely".to_string()
        }
    })
    .await;

    let query = json!({
        "query": {"type": "match", "field": "title", "text": "rust"},
        "size": 20
    });
    let (status, body) = post(&c.a_url, "/v1/indices/posts/_search", query.clone()).await;
    assert_eq!(status, 200, "{body}");
    let hits = body["hits"].as_array().expect("hits").clone();
    assert!(
        hits.len() >= 2,
        "expected matches on both nodes, got {}: {body}",
        hits.len()
    );

    let scores: Vec<f64> = hits.iter().map(|h| h["score"].as_f64().unwrap()).collect();
    let spread = scores.iter().cloned().fold(f64::MIN, f64::max)
        - scores.iter().cloned().fold(f64::MAX, f64::min);
    assert!(
        spread < 1e-6,
        "the same document text scored differently depending on its node: {scores:?}. \
         That is per-shard idf, which global statistics exist to remove."
    );

    // And asking the other node must give the same ranking: a search is not
    // supposed to depend on which node received it.
    let (status, from_b) = post(&c.b_url, "/v1/indices/posts/_search", query).await;
    assert_eq!(status, 200, "{from_b}");
    let ids = |v: &[Value]| -> Vec<String> {
        v.iter()
            .map(|h| h["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        ids(&hits),
        ids(from_b["hits"].as_array().unwrap()),
        "the two nodes disagreed about the ranking"
    );
    c.stop().await;
}

#[tokio::test]
async fn a_search_is_refused_rather_than_answered_without_a_node() {
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    c.fill(|_, _| "a post".to_string()).await;
    let kept = c.by_node["a"].len();

    let _ = c.b.shutdown().await;

    // The default is to refuse. Elasticsearch would answer 200 here with a
    // smaller number and a failed-shard count that almost nothing reads.
    let (status, body) = post(
        &c.a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(
        status, 500,
        "a search missing a node must not look fine: {body}"
    );
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("allow_partial_search_results"),
        "the refusal should say how to ask for the partial answer: {message}"
    );

    // Having been told, the caller can have it -- marked, not disguised.
    let res = reqwest::Client::new()
        .post(format!(
            "{}/v1/indices/posts/_search?allow_partial_search_results=true",
            c.a_url
        ))
        .json(&json!({"query": {"type": "match_all"}, "size": 20}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(
        body["total"], kept,
        "the partial answer should hold exactly a's documents: {body}"
    );
    assert_eq!(
        body["timed_out"], true,
        "a partial answer must be marked as one, or it cannot be told from a \
         complete answer that happens to be smaller: {body}"
    );

    let _ = c.a.shutdown().await;
}

#[tokio::test]
async fn query_then_fetch_skips_the_statistics_round_trip() {
    // Opting out gives up comparable scores, not completeness.
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    c.fill(|_, _| "a post about rust".to_string()).await;

    let res = reqwest::Client::new()
        .post(format!(
            "{}/v1/indices/posts/_search?search_type=query_then_fetch",
            c.a_url
        ))
        .json(&json!({"query": {"type": "match_all"}, "size": 20}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["total"], 8, "{body}");

    // A search_type Kaus does not implement is refused rather than ignored:
    // quietly running a different search than the one asked for is how a
    // caller comes to trust scores that were never computed that way.
    let res = reqwest::Client::new()
        .post(format!(
            "{}/v1/indices/posts/_search?search_type=dfs_query_and_fetch",
            c.a_url
        ))
        .json(&json!({"query": {"type": "match_all"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 400);

    c.stop().await;
}

// ------------------------------------------------ with credentials on ---

/// A credentials file giving `reader` the run of `posts` and nothing else.
fn auth_file(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("credentials.json");
    let creds = json!({
        "users": {
            "reader": {
                "password_hash": kaus_auth::secret::hash_password("reader-pw").unwrap(),
                "roles": ["posts-reader"]
            },
            "nobody": {
                "password_hash": kaus_auth::secret::hash_password("nobody-pw").unwrap(),
                "roles": []
            }
        },
        "roles": {
            "posts-reader": {
                "cluster": [],
                "indices": [{"names": ["posts"], "privileges": ["all"]}]
            }
        }
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&creds).unwrap()).unwrap();
    path
}

async fn get_as(base: &str, path: &str, user: &str, pw: &str) -> (u16, Value) {
    let res = reqwest::Client::new()
        .get(format!("{base}{path}"))
        .basic_auth(user, Some(pw))
        .send()
        .await
        .unwrap();
    (
        res.status().as_u16(),
        res.json().await.unwrap_or(Value::Null),
    )
}

async fn post_as(base: &str, path: &str, body: Value, user: &str, pw: &str) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{base}{path}"))
        .basic_auth(user, Some(pw))
        .json(&body)
        .send()
        .await
        .unwrap();
    (
        res.status().as_u16(),
        res.json().await.unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_search_across_nodes_carries_the_callers_credentials() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = (free_port(), free_port());
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));

    let mut cfg_a = node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]);
    cfg_a.auth_file = Some(auth_file(dir_a.path()));
    let mut cfg_b = node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]);
    cfg_b.auth_file = Some(auth_file(dir_b.path()));

    let a = kaus_server::start(cfg_a).await.expect("node a starts");
    let b = kaus_server::start(cfg_b).await.expect("node b starts");

    let nodes = ["a", "a", "b", "b"];
    for (base, who) in [(&a_url, "a"), (&b_url, "b")] {
        let res = reqwest::Client::new()
            .put(format!("{base}/v1/indices/posts"))
            .basic_auth("reader", Some("reader-pw"))
            .json(&schema(nodes))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 201, "creating the index on {who}");
    }

    let by_node = tenants_by_node(nodes);
    for (owner, tenants) in &by_node {
        let base = if owner == "a" { &a_url } else { &b_url };
        let body: String = tenants
            .iter()
            .map(|t| {
                serde_json::to_string(&json!({
                    "op": "index",
                    "doc": {"id": t, "tenant": t, "title": "a post"}
                }))
                .unwrap()
                    + "\n"
            })
            .collect();
        let res = reqwest::Client::new()
            .post(format!("{base}/v1/indices/posts/_bulk?refresh=true"))
            .basic_auth("reader", Some("reader-pw"))
            .header("content-type", "application/x-ndjson")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
        let got: Value = res.json().await.unwrap();
        assert_eq!(got["errors"], false, "writing {owner}'s tenants: {got}");
    }

    // The scatter reaches the other node, which authenticates the caller's
    // own credentials rather than trusting the node that relayed them.
    let (status, body) = post_as(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
        "reader",
        "reader-pw",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["total"], 8,
        "the peer's half is missing, which is what happens when a forwarded \
         request arrives without credentials: {body}"
    );

    // No credentials, no search -- the coordinator refuses before it scatters.
    let res = reqwest::Client::new()
        .post(format!("{a_url}/v1/indices/posts/_search"))
        .json(&json!({"query": {"type": "match_all"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);

    // The internal endpoints are not a way around authorization. `nobody`
    // has no roles, so reading posts through the endpoint a coordinator uses
    // is refused exactly as reading it the ordinary way would be.
    let (status, _) = post_as(
        &b_url,
        "/_internal/posts/_shard_search",
        json!({"req": {"index": "posts", "query": {"type": "match_all"}}}),
        "nobody",
        "nobody-pw",
    )
    .await;
    assert_eq!(
        status, 403,
        "the internal shard search must check the same permission as a search"
    );
    let (status, _) = post_as(
        &b_url,
        "/_internal/posts/_term_stats",
        json!({"index": "posts", "query": {"type": "match_all"}}),
        "nobody",
        "nobody-pw",
    )
    .await;
    assert_eq!(status, 403);

    // And the index in the path is the index that was authorized, so a body
    // naming a different one is refused rather than quietly obeyed.
    let (status, body) = post_as(
        &b_url,
        "/_internal/posts/_shard_search",
        json!({"req": {"index": "secrets", "query": {"type": "match_all"}}}),
        "reader",
        "reader-pw",
    )
    .await;
    assert_eq!(
        status, 400,
        "a body naming another index would make the permission check meaningless: {body}"
    );

    // A probe still needs nothing.
    let (status, _) = get_as(&a_url, "/healthz", "reader", "reader-pw").await;
    assert_eq!(status, 200);

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}
