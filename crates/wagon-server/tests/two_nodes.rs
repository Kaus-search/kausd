//! Two nodes, one index, shards split between them.
//!
//! Everything else about placement is tested inside the engine, where no
//! sockets are involved. This is the part that can only be shown with two
//! real servers: that a request arriving at the node which cannot answer it
//! reaches the one that can, and that the caller cannot tell the difference.

use serde_json::{json, Value};
use wagon_server::config::Config;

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
            {"name": "title", "type": "text"},
            {"name": "at", "type": "date", "fast": true}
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
    // Small enough that a snapshot has whole segments of log to let go of.
    cfg.wal_segment_bytes = 500;
    cfg
}

/// Two free ports, chosen together and released together.
///
/// Each node has to be told the other's address before either starts, and
/// `127.0.0.1:0` only reveals a port once it is already listening, so the
/// ports have to be taken and let go before the nodes bind them.
///
/// **From below the range the operating system hands out.** Between looking at a
/// port and binding it, any connection another test opens can be given that
/// port, and starting the first node takes long enough for it to happen. Every
/// process looks in a stretch of its own, and never at one port twice.
fn free_ports() -> (u16, u16) {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let first = 10_000 + (std::process::id() % 200) as u16 * 100;
    let free = || loop {
        let port = first + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    };
    (free(), free())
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
    let (port_a, port_b) = free_ports();
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));

    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");

    // The same index on both, with the same placement: it is the schema that
    // makes them agree, so each is told the same one.
    // One call: the placement names both nodes, so the schema travels with
    // it. See `creating_an_index_reaches_every_node_it_places_shards_on`.
    let (status, body) = put(&a_url, "/v1/indices/posts", schema(nodes)).await;
    assert_eq!(status, 201, "creating the index: {body}");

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
    a: wagon_server::Running,
    b: wagon_server::Running,
    by_node: std::collections::BTreeMap<String, Vec<String>>,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Cluster {
    async fn start(nodes: [&str; 4]) -> Cluster {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let (port_a, port_b) = free_ports();
        let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
        let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
        let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
            .await
            .expect("node a starts");
        let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
            .await
            .expect("node b starts");
        let (status, body) = put(&a_url, "/v1/indices/posts", schema(nodes)).await;
        assert_eq!(status, 201, "creating the index: {body}");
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

    // A search_type Wagon does not implement is refused rather than ignored:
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
                "password_hash": wagon_auth::secret::hash_password("reader-pw").unwrap(),
                "roles": ["posts-reader"]
            },
            "nobody": {
                "password_hash": wagon_auth::secret::hash_password("nobody-pw").unwrap(),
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
    let (port_a, port_b) = free_ports();
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));

    let mut cfg_a = node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]);
    cfg_a.auth_file = Some(auth_file(dir_a.path()));
    let mut cfg_b = node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]);
    cfg_b.auth_file = Some(auth_file(dir_b.path()));

    let a = wagon_server::start(cfg_a).await.expect("node a starts");
    let b = wagon_server::start(cfg_b).await.expect("node b starts");

    let nodes = ["a", "a", "b", "b"];
    // One call, which carries the caller's credentials to the other node
    // along with the schema: a creation that spanned nodes on the strength
    // of being a node would let anyone who could reach this one create an
    // index everywhere.
    let res = reqwest::Client::new()
        .put(format!("{a_url}/v1/indices/posts"))
        .basic_auth("reader", Some("reader-pw"))
        .json(&schema(nodes))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 201, "creating the index");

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

// ----------------------------------------------------- replicated shards ---

/// Two nodes, four shards, two copies of each: a and b each hold every
/// shard, one as primary and one as replica.
fn mirrored() -> Value {
    json!([["a", "b"], ["a", "b"], ["b", "a"], ["b", "a"]])
}

async fn start_pair(
    placement: Value,
) -> (
    String,
    String,
    wagon_server::Running,
    wagon_server::Running,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = free_ports();
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");
    let schema = json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "tenant", "type": "keyword", "fast": true},
            {"name": "title", "type": "text"},
            {"name": "at", "type": "date", "fast": true}
        ],
        "shards": 4,
        "routing_field": "tenant",
        "shard_nodes": placement,
    });
    // Created once. The placement names both nodes, so the schema reaches b
    // without being sent there separately -- checked on its own by
    // `creating_an_index_reaches_every_node_it_places_shards_on`, and
    // relied on by every test that uses this helper.
    let (status, body) = put(&a_url, "/v1/indices/posts", schema).await;
    assert_eq!(status, 201, "creating the index: {body}");
    (a_url, b_url, a, b, dir_a, dir_b)
}

async fn write_tenants(base: &str, tenants: &[String], title: &str) {
    let lines: Vec<Value> = tenants
        .iter()
        .map(|t| json!({"op": "index", "doc": {"id": t, "tenant": t, "title": title}}))
        .collect();
    let (status, body) = bulk(base, "posts", &lines).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["errors"], false, "{body}");
}

/// One document, by itself, so a test can see the status of a single write
/// rather than a bulk's per-item errors.
async fn write_one(base: &str, tenant: &str, title: &str) -> (u16, Value) {
    bulk(
        base,
        "posts",
        &[json!({"op": "index",
                 "doc": {"id": format!("{tenant}-{title}"), "tenant": tenant, "title": title}})],
    )
    .await
}

fn all_tenants() -> Vec<String> {
    (0..8).map(|i| format!("t{i}")).collect()
}

#[tokio::test]
async fn a_write_reaches_every_copy_before_it_is_answered() {
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    // Written through a, which is primary for two shards and replica for
    // the other two: the request is split and both halves are replicated.
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    for (who, base) in [("a", &a_url), ("b", &b_url)] {
        let (status, body) = post(
            base,
            "/v1/indices/posts/_search",
            json!({"query": {"type": "match_all"}, "size": 20}),
        )
        .await;
        assert_eq!(status, 200, "asking {who}: {body}");
        assert_eq!(body["total"], 8, "node {who}: {body}");
    }
    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn losing_a_node_does_not_lose_the_index() {
    // The whole claim of replication: every shard has a second copy, so one
    // node can go and every document is still there.
    let (a_url, _b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    let _ = b.shutdown().await;

    // a is primary for two shards and holds replicas of the other two. It
    // can answer for all four without b, and without being asked to accept
    // a partial answer.
    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(
        status, 200,
        "a holds a copy of every shard and should have needed nothing from b: {body}"
    );
    assert_eq!(
        body["total"], 8,
        "the replicas did not have the documents: {body}"
    );
    assert_eq!(
        body["timed_out"], false,
        "nothing was missing, so nothing should be marked missing: {body}"
    );

    let _ = a.shutdown().await;
}

#[tokio::test]
async fn a_replica_that_missed_writes_is_caught_up_by_the_next_one() {
    // The catch-up path, which is the same path as the steady state: the
    // primary sends from where the replica says it is, not from where the
    // primary thinks it should be.
    let (a_url, b_url, a, b, _da, db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "the first batch").await;

    // b goes away. Only the shards a leads can still be written -- with no
    // primary there is no one allowed to write to the others, which is the
    // cost of not promoting automatically.
    let _ = b.shutdown().await;
    let while_away: Vec<String> = (100..108)
        .map(|i| format!("t{i}"))
        .filter(|t| primary_of_tenant(t) == "a")
        .collect();
    assert!(!while_away.is_empty(), "need tenants a leads");
    write_tenants(&a_url, &while_away, "written while b was away").await;

    // b comes back on the same data directory and the same address.
    let addr_b = b_url.trim_start_matches("http://").to_string();
    let b = wagon_server::start(node(db.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b restarts");

    // One more write to a shard a leads is enough: the push asks b where it
    // is and sends everything since, not just the newest event.
    let nudge: Vec<String> = (200..208)
        .map(|i| format!("t{i}"))
        .filter(|t| primary_of_tenant(t) == "a")
        .take(1)
        .collect();
    write_tenants(&a_url, &nudge, "the write that catches b up").await;

    let expected = 8 + while_away.len() + nudge.len();

    // Now a can go, and b alone must still have everything.
    let _ = a.shutdown().await;
    let (status, body) = post(
        &b_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 50}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["total"], expected,
        "b was not caught up: it is missing what was written while it was down. {body}"
    );
    let _ = b.shutdown().await;
}

/// Which node leads the shard a tenant routes to, under `mirrored()`.
fn primary_of_tenant(tenant: &str) -> &'static str {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in tenant.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    match (hash % 4) as usize {
        0 | 1 => "a",
        _ => "b",
    }
}

#[tokio::test]
async fn a_replica_does_not_apply_a_write_of_its_own() {
    // A write sent to the node that holds the replica must be applied by the
    // primary, not locally. If both applied it, each would have a document
    // the other did not, and the next thing the primary replicated would
    // overwrite the replica's -- a write acknowledged and then lost.
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;

    // Send everything to b, including the tenants whose primary is a.
    write_tenants(&b_url, &all_tenants(), "written through b").await;

    // Then stop b entirely. If b had applied a's shards locally instead of
    // forwarding, those documents would exist only on b and vanish here.
    let _ = b.shutdown().await;
    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["total"], 8,
        "documents written through the replica did not reach the primary: {body}"
    );
    let _ = a.shutdown().await;
}

// ------------------------------------------------- backup across the cluster ---

async fn delete(base: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .delete(format!("{base}{path}"))
        .send()
        .await
        .expect("request");
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Four shards split across two nodes, no replication: the plainest case in
/// which a backup has to span machines to be a backup at all.
fn split() -> Value {
    json!(["a", "a", "b", "b"])
}

#[tokio::test]
async fn a_backup_and_restore_span_the_cluster() {
    let repo_dir = tempfile::tempdir().unwrap();
    let (a_url, b_url, a, b, _da, _db) = start_pair(split()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    // The repository has to exist on both nodes: each writes its own shards
    // into it, and here that means the same directory.
    let repo = json!({"type": "fs", "settings": {"location": repo_dir.path().to_string_lossy()}});
    for (who, base) in [("a", &a_url), ("b", &b_url)] {
        let (status, body) = put(base, "/v1/_snapshot/backups", repo.clone()).await;
        assert_eq!(status, 200, "registering the repository on {who}: {body}");
    }

    // One call, which reaches both nodes: a backup that covered only the
    // shards of the node that was asked would be a fraction of the index,
    // and nothing in the result would say which fraction.
    let (status, body) = put(&a_url, "/v1/_snapshot/backups/monday", json!({})).await;
    assert_eq!(status, 200, "{body}");
    let covered: Vec<&str> = body["indices"]
        .as_array()
        .expect("indices")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        covered,
        vec!["posts$0", "posts$1", "posts$2", "posts$3"],
        "every shard, from both nodes, in one call: {body}"
    );

    // Now lose the index entirely.
    for (who, base) in [("a", &a_url), ("b", &b_url)] {
        let (status, body) = delete(base, "/v1/indices/posts").await;
        assert_eq!(status, 200, "deleting on {who}: {body}");
    }
    let (status, body) = post(
        &a_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}}),
    )
    .await;
    assert_eq!(status, 404, "the index should be gone: {body}");

    // One restore call, which reaches both nodes.
    let (status, body) = post(&a_url, "/v1/_snapshot/backups/monday/_restore", json!({})).await;
    assert_eq!(status, 200, "{body}");
    let restored = &body["indices"][0];
    assert_eq!(restored["index"], "posts", "{body}");
    assert_eq!(
        restored["shards"]["a"],
        json!([0, 1]),
        "node a should have restored the shards it owns: {body}"
    );
    assert_eq!(
        restored["shards"]["b"],
        json!([2, 3]),
        "node b should have restored its own, from the same one call: {body}"
    );

    // Every document is back, and the index works for writes again.
    for (who, base) in [("a", &a_url), ("b", &b_url)] {
        let (status, body) = post(
            base,
            "/v1/indices/posts/_search",
            json!({"query": {"type": "match_all"}, "size": 20}),
        )
        .await;
        assert_eq!(status, 200, "asking {who}: {body}");
        assert_eq!(body["total"], 8, "node {who} is missing documents: {body}");
    }
    write_tenants(
        &a_url,
        &["t-after".to_string()],
        "written after the restore",
    )
    .await;
    let (status, body) = post(
        &b_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["total"], 9,
        "a restored index must take writes: {body}"
    );

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn a_restore_will_not_overwrite_an_index_that_is_there() {
    // Swapping the files under an index that is being read from is a
    // different problem from creating one, and this refuses it rather than
    // getting it half right.
    let repo_dir = tempfile::tempdir().unwrap();
    let (a_url, b_url, a, b, _da, _db) = start_pair(split()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    let repo = json!({"type": "fs", "settings": {"location": repo_dir.path().to_string_lossy()}});
    for base in [&a_url, &b_url] {
        put(base, "/v1/_snapshot/backups", repo.clone()).await;
    }
    put(&a_url, "/v1/_snapshot/backups/monday", json!({})).await;

    let (status, body) = post(&a_url, "/v1/_snapshot/backups/monday/_restore", json!({})).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Delete it first"),
        "the refusal should say what to do instead: {body}"
    );

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

// ---------------------------------------------------------- cluster health ---

async fn get_json(base: &str, path: &str) -> (u16, Value) {
    let r = reqwest::get(format!("{base}{path}"))
        .await
        .expect("request");
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn health_turns_yellow_when_a_shard_loses_a_copy() {
    // The endpoint an operator pages on. It used to answer `green` from a
    // constant, which on one node holding everything was true and on a
    // cluster was a lie told to exactly the person who needs the truth.
    let (a_url, _b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    let (status, body) = get_json(&a_url, "/_cluster/health").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "green", "both nodes are up: {body}");
    assert_eq!(body["number_of_nodes"], 2, "{body}");
    assert_eq!(body["active_shards"], 8, "four shards, two copies: {body}");
    assert_eq!(body["unassigned_shards"], 0, "{body}");

    let _ = b.shutdown().await;

    let (status, body) = get_json(&a_url, "/_cluster/health").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["status"], "yellow",
        "every shard still has a copy here, and one failure from now none will: {body}"
    );
    assert_eq!(body["number_of_nodes"], 1, "{body}");
    assert_eq!(body["active_shards"], 4, "{body}");
    assert_eq!(body["unassigned_shards"], 4, "{body}");
    assert_eq!(
        body["active_primary_shards"], 2,
        "two shards lost the node leading them, so they take no writes: {body}"
    );

    let _ = a.shutdown().await;
}

#[tokio::test]
async fn health_turns_red_when_a_shard_has_no_copy_left() {
    // An unreplicated index split across two nodes: losing one loses half
    // the shards outright, and nothing can read them.
    let (a_url, _b_url, a, b, _da, _db) = start_pair(split()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    let (_, body) = get_json(&a_url, "/_cluster/health").await;
    assert_eq!(
        body["status"], "green",
        "one copy each and both nodes up is not yellow: a shard given one copy \
         has all of them. {body}"
    );

    let _ = b.shutdown().await;

    let (_, body) = get_json(&a_url, "/_cluster/health").await;
    assert_eq!(body["status"], "red", "{body}");
    assert_eq!(body["active_shards"], 2, "{body}");
    assert_eq!(body["unassigned_shards"], 2, "{body}");

    let _ = a.shutdown().await;
}

#[tokio::test]
async fn cat_shards_shows_every_copy_and_who_leads_it() {
    let (a_url, _b_url, a, b, _da, _db) = start_pair(mirrored()).await;

    let r = reqwest::get(format!("{a_url}/_cat/shards?v"))
        .await
        .expect("request");
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        vec!["index", "shard", "prirep", "where", "node"],
        "the header should be OpenSearch's column names: {text}"
    );
    // Four shards, two copies each, from either node's point of view.
    assert_eq!(lines.len(), 9, "a header and eight copies: {text}");
    assert_eq!(
        text.matches(" p ").count(),
        4,
        "one leader per shard: {text}"
    );
    assert_eq!(
        text.matches(" r ").count(),
        4,
        "one follower per shard: {text}"
    );

    // And the same thing as JSON, for anything that is not a person.
    let r = reqwest::get(format!("{a_url}/_cat/indices?format=json"))
        .await
        .expect("request");
    let rows: Value = r.json().await.unwrap();
    assert_eq!(rows[0]["index"], "posts", "{rows}");
    assert_eq!(rows[0]["pri"], "4", "{rows}");
    assert_eq!(rows[0]["rep"], "1", "one copy beyond the leader: {rows}");

    // `_cat/nodes` has to ask, so it sees a node go.
    let _ = b.shutdown().await;
    let r = reqwest::get(format!("{a_url}/_cat/nodes"))
        .await
        .expect("request");
    let text = r.text().await.unwrap();
    assert!(
        text.contains("unreachable"),
        "b is down and this should say so: {text}"
    );

    let _ = a.shutdown().await;
}

#[tokio::test]
async fn an_elasticsearch_client_can_search_across_nodes_too() {
    // The `/v1` route scattered and the Elasticsearch-compatible one did
    // not, so Wagon was a drop-in replacement only for callers who knew to
    // stop being one: the same search was answered through one path and
    // refused through the other.
    let (a_url, b_url, a, b, _da, _db) = start_pair(split()).await;
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;

    for (who, base) in [("a", &a_url), ("b", &b_url)] {
        let (status, body) = post(
            base,
            "/posts/_search",
            json!({"query": {"match_all": {}}, "size": 20}),
        )
        .await;
        assert_eq!(status, 200, "asking {who}: {body}");
        assert_eq!(
            body["hits"]["total"]["value"], 8,
            "node {who} answered from its own shards only: {body}"
        );
    }

    // And the options mean the same thing on both surfaces.
    let (status, body) = post(
        &a_url,
        "/posts/_search?search_type=nonsense",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(status, 400, "an unknown search_type is refused: {body}");

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn creating_an_index_reaches_every_node_it_places_shards_on() {
    // The schema is a file each node reads at boot, not an event on the
    // log, so nothing carried it across. A schema on one node alone left
    // the others rejecting replicated writes and unable to answer a
    // scattered search, and nothing said so until a write failed.
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let (port_a, port_b) = free_ports();
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts");
    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("node b starts");

    // Created once, on a only.
    let (status, body) = put(
        &a_url,
        "/v1/indices/posts",
        json!({
            "fields": [
                {"name": "id", "type": "keyword", "fast": true},
                {"name": "tenant", "type": "keyword", "fast": true},
                {"name": "title", "type": "text"}
            ],
            "shards": 4,
            "routing_field": "tenant",
            "shard_nodes": ["a", "a", "b", "b"],
        }),
    )
    .await;
    assert_eq!(status, 201, "{body}");

    // b knows it without being told separately. Asked by listing rather
    // than by `GET /v1/indices/posts`, which reports statistics and so
    // needs every shard -- b holds two of the four.
    let (status, body) = get_json(&b_url, "/v1/indices").await;
    assert_eq!(status, 200, "{body}");
    let names: Vec<&str> = body
        .as_array()
        .or_else(|| body["indices"].as_array())
        .expect("a list of indices")
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v["name"].as_str()))
        .collect();
    assert!(
        names.contains(&"posts"),
        "b holds shards of this index and should have been given the schema: {body}"
    );

    // And the cluster works end to end from the one call.
    write_tenants(&a_url, &all_tenants(), "a post about rust").await;
    let (status, body) = post(
        &b_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 8, "{body}");

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn a_node_can_take_over_the_shards_of_one_that_is_gone() {
    // Without this, losing a node loses writes to its shards for as long as
    // it takes a person to notice, edit the schema by hand and restart --
    // reads kept working from the copy, which made it quieter and worse.
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "before the failover").await;

    // a leads shards 0 and 1 in `mirrored()`; find a tenant it leads.
    let stranded: Vec<String> = all_tenants()
        .into_iter()
        .filter(|t| primary_of_tenant(t) == "a")
        .collect();
    assert!(
        !stranded.is_empty(),
        "the placement should give a some shards"
    );

    let _ = a.shutdown().await;

    // Writing to a's shards now fails: b holds the data but does not lead.
    // The bulk answers 200 with the failure inside it, as a bulk does; what
    // matters is that the document was not taken. A node holding only a copy
    // must refuse rather than accept and diverge from the leader it cannot
    // see.
    let (_, body) = write_one(&b_url, &stranded[0], "while a is down").await;
    assert_eq!(
        body["errors"], true,
        "a write to a shard whose leader is gone must fail, not be taken by a \
         node that only holds a copy: {body}"
    );
    assert_eq!(body["items"][0]["status"], 503, "{body}");

    let (status, body) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{body}");
    let promoted = body["promoted"].as_array().expect("promoted list");
    assert_eq!(
        promoted.len(),
        2,
        "b should have taken over both of a's shards: {body}"
    );
    for p in promoted {
        assert_eq!(p["from"], "a", "{body}");
        assert!(
            p["epoch"]["by"].as_str().is_some(),
            "a promotion must claim an epoch, or nothing fences the old leader: {body}"
        );
    }

    // And now the writes that were refused go through.
    let (status, body) = write_one(&b_url, &stranded[0], "after the failover").await;
    assert_eq!(status, 200, "{body}");

    // Nothing was lost in the move.
    let (status, body) = post(
        &b_url,
        "/v1/indices/posts/_search",
        json!({"query": {"type": "match_all"}, "size": 50}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total"], 9, "8 written before, 1 after: {body}");

    let _ = b.shutdown().await;
}

/// The node that was replaced comes back with the placement it went down with,
/// in which it leads.
#[tokio::test]
async fn a_node_that_comes_back_does_not_lead_what_was_taken_over() {
    let (a_url, b_url, a, b, dir_a, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "before").await;
    let stranded: Vec<String> = all_tenants()
        .into_iter()
        .filter(|t| primary_of_tenant(t) == "a")
        .collect();
    let _ = a.shutdown().await;
    let (status, body) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = write_one(&b_url, &stranded[0], "while a was away").await;
    assert_eq!(body["errors"], false, "{body}");

    let addr_a = a_url.trim_start_matches("http://");
    let a = wagon_server::start(node(dir_a.path(), "a", addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts again");
    let (_, body) = write_one(&a_url, &stranded[0], "after a came back").await;
    assert_eq!(body["errors"], false, "{body}");

    for url in [&a_url, &b_url] {
        let (status, body) = post(
            url,
            "/v1/indices/posts/_search",
            json!({"query": {"type": "match_all"}, "size": 50}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total"], 10, "asked at {url}: {body}");
    }
    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

async fn total(url: &str) -> u64 {
    let all = json!({"query": {"type": "match_all"}, "size": 0});
    let (status, body) = post(url, "/v1/indices/posts/_search", all).await;
    assert_eq!(status, 200, "{body}");
    body["total"].as_u64().unwrap()
}

/// Wait for something that happens in the background.
async fn soon(what: &str, mut is_so: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if is_so().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("never happened: {what}");
}

/// Every document `node` holds of each shard, whoever leads it.
fn held(node: &wagon_server::Running) -> Vec<u64> {
    let engine = node.engine();
    engine.refresh("posts").unwrap();
    let mut out = Vec::new();
    for from in ["a", "b"] {
        let stream = &engine.log_streams("posts").unwrap()[0];
        let copies = engine.copies_at("posts", from, stream).unwrap();
        out.extend(copies.values().map(|at| at.next));
    }
    out
}

/// A copy whose place in the log is gone from the log.
///
/// It was away for longer than the leader keeps log, so there is a gap that
/// nothing can be sent for. It used to stay behind for good, and to be found
/// out only when the leader was lost.
#[tokio::test]
async fn a_copy_that_missed_too_much_is_sent_the_whole_shard() {
    let (a_url, b_url, a, b, dir_a, dir_b) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "before").await;
    let (addr_a, addr_b) = (a_url.replace("http://", ""), b_url.replace("http://", ""));
    let _ = b.shutdown().await;

    // Enough to leave several segments of log behind, then a snapshot, which
    // is what lets the log go.
    let mine: Vec<String> = all_tenants()
        .into_iter()
        .filter(|t| primary_of_tenant(t) == "a")
        .collect();
    let mut wrote = 8;
    for i in 0..60 {
        let (_, body) = write_one(&a_url, &mine[i % mine.len()], &format!("{i}")).await;
        assert_eq!(body["errors"], false, "{body}");
        wrote += 1;
    }
    a.engine().snapshot().unwrap();
    let stream = a.engine().log_streams("posts").unwrap().remove(0);
    let first = a.engine().log_batch("posts", &stream, 0, 1).unwrap();
    assert!(
        first.first().is_none_or(|e| e.offset > 8),
        "the log still goes back to where b is, so this proves nothing"
    );

    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("b starts again");
    let a_end = a.engine().feeds("posts", &b_url, &stream).unwrap().end;
    // Nothing more is written. It is brought back all the same.
    soon("b caught up", async || {
        held(&b).iter().all(|next| *next == a_end)
    })
    .await;

    let _ = a.shutdown().await;
    let (status, body) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(total(&b_url).await, wrote);

    // And the other way: a comes back, follows, and is what b is.
    let (_, body) = write_one(&b_url, &mine[0], "led by b").await;
    assert_eq!(body["errors"], false, "{body}");
    let a = wagon_server::start(node(dir_a.path(), "a", &addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("a starts again");
    soon("a follows b", async || {
        let at = held(&a);
        let end = b.engine().feeds("posts", &a_url, &stream).unwrap().end;
        at.len() == 4 && at.iter().all(|next| *next == end)
    })
    .await;
    let _ = b.shutdown().await;
    let (status, body) = post(&a_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(total(&a_url).await, wrote + 1);
    let _ = a.shutdown().await;
}

/// An index deleted and made again while a node was away has the same name and
/// nothing else in common with the one that node has.
#[tokio::test]
async fn a_copy_of_an_index_that_was_made_again_starts_again() {
    let (a_url, b_url, a, b, _dir_a, dir_b) =
        start_pair(json!([["a", "b"], ["a", "b"], ["a", "b"], ["a", "b"]])).await;
    write_tenants(&a_url, &all_tenants(), "the first one").await;
    let addr_b = b_url.replace("http://", "");
    let (_, schema) = get_json(&a_url, "/v1/indices/posts").await;
    let _ = b.shutdown().await;
    a.engine().delete_index("posts").unwrap();
    let schema = serde_json::from_value(schema["schema"].clone()).unwrap();
    a.engine().create_index(schema).unwrap();
    for i in 0..12 {
        write_one(&a_url, "t0", &format!("second {i}")).await;
    }

    let b = wagon_server::start(node(dir_b.path(), "b", &addr_b, vec![format!("a={a_url}")]))
        .await
        .expect("b starts again");
    soon("b has the second index", async || {
        held(&b).iter().all(|next| *next == 12)
    })
    .await;
    let _ = a.shutdown().await;
    post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(total(&b_url).await, 12);
    let _ = b.shutdown().await;
}

/// A field is added on every node that keeps the index, whichever one is told
/// of it, and before the first document that has it.
///
/// It used to be added on the node that was asked. The others took the
/// documents, dropped the ones with a field they did not know, and said
/// nothing.
#[tokio::test]
async fn a_new_field_reaches_every_copy() {
    let (a_url, b_url, a, b, dir_a, _db) = start_pair(mirrored()).await;
    let one_shard = json!({
        "fields": [{"name": "id", "type": "keyword", "fast": true}],
        "shard_nodes": [["a", "b"]],
    });
    let (status, body) = put(&a_url, "/v1/indices/notes", one_shard).await;
    assert_eq!(status, 201, "{body}");
    let fields = async |base: &str| {
        let (_, body) = get_json(base, "/notes/_mapping").await;
        let fields = body["notes"]["mappings"]["properties"].as_object();
        fields.unwrap().keys().cloned().collect::<Vec<_>>()
    };

    let mapping = |name: &str| json!({"properties": {name: {"type": "keyword"}}});
    for (base, name) in [(&a_url, "mapped_at_a"), (&b_url, "mapped_at_b")] {
        let (status, body) = put(base, "/notes/_mapping", mapping(name)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(fields(&a_url).await, fields(&b_url).await);
    }
    for (base, id) in [(&a_url, "at_a"), (&b_url, "at_b")] {
        let doc = json!({format!("written_{id}"): "x"});
        let (status, body) = put(base, &format!("/notes/_doc/{id}"), doc).await;
        assert_eq!(status, 201, "{body}");
    }
    assert_eq!(fields(&a_url).await.len(), 5);
    assert_eq!(fields(&a_url).await, fields(&b_url).await);

    // With `a` gone, `b` has both documents, and takes another field.
    let _ = a.shutdown().await;
    let (status, body) = post(&b_url, "/v1/_cluster/promote", json!({"index": "notes"})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = put(&b_url, "/notes/_mapping", mapping("while_a_was_away")).await;
    assert_eq!(status, 200, "{body}");
    for id in ["at_a", "at_b"] {
        let (status, body) = get_json(&b_url, &format!("/notes/_doc/{id}")).await;
        assert_eq!(status, 200, "{id}: {body}");
    }

    // Which `a` does not have when it comes back, and is no reason for it to
    // go on leading.
    let addr_a = a_url.trim_start_matches("http://");
    let a = wagon_server::start(node(dir_a.path(), "a", addr_a, vec![format!("b={b_url}")]))
        .await
        .expect("node a starts again");
    let doc = json!({"while_a_was_away": "x"});
    let (status, body) = put(&a_url, "/notes/_doc/after", doc).await;
    assert_eq!(status, 201, "{body}");
    soon("a has the field and the document", async || {
        let (stream, engine) = (a.engine().log_streams("notes").unwrap(), a.engine());
        let at = engine.copies_at("notes", "b", &stream[0]).unwrap();
        let end = b.engine().feeds("notes", &a_url, &stream[0]).unwrap().end;
        fields(&a_url).await == fields(&b_url).await && at.get(&0).is_some_and(|c| c.next == end)
    })
    .await;
    let _ = b.shutdown().await;
    let (status, body) = post(&a_url, "/v1/_cluster/promote", json!({"index": "notes"})).await;
    assert_eq!(status, 200, "{body}");
    for id in ["at_a", "at_b", "after"] {
        let (status, body) = get_json(&a_url, &format!("/notes/_doc/{id}")).await;
        assert_eq!(status, 200, "{id}: {body}");
    }
    let _ = a.shutdown().await;
}

/// With credentials on, a node has none of its own: copies are kept up to
/// date, brought back and handed over with those of whoever is writing.
#[tokio::test]
async fn copies_are_kept_with_the_callers_credentials() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (port_a, port_b) = free_ports();
    let (addr_a, addr_b) = (format!("127.0.0.1:{port_a}"), format!("127.0.0.1:{port_b}"));
    let (a_url, b_url) = (format!("http://{addr_a}"), format!("http://{addr_b}"));
    let start = async |dir: &std::path::Path, id: &str, addr: &str, peer: String| {
        let mut cfg = node(dir, id, addr, vec![peer]);
        cfg.auth_file = Some(auth_file(dir));
        wagon_server::start(cfg).await.expect("the node starts")
    };
    let a = start(dir_a.path(), "a", &addr_a, format!("b={b_url}")).await;
    let b = start(dir_b.path(), "b", &addr_b, format!("a={a_url}")).await;
    let ask = async |method: reqwest::Method, url: String, body: Value| {
        let sent = reqwest::Client::new()
            .request(method, url)
            .basic_auth("reader", Some("reader-pw"))
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            sent.status().as_u16(),
            sent.json().await.unwrap_or(Value::Null),
        )
    };
    let write = async |base: &str, id: &str| {
        let url = format!("{base}/posts/_doc/{id}");
        let doc = json!({format!("field_{}", &id[..1]): "x"});
        let (status, body) = ask(reqwest::Method::PUT, url, doc).await;
        assert_eq!(status, 201, "{id}: {body}");
    };
    let schema = json!({
        "fields": [{"name": "id", "type": "keyword", "fast": true}],
        "shard_nodes": [["a", "b"]],
    });
    let url = format!("{a_url}/v1/indices/posts");
    let (status, body) = ask(reqwest::Method::PUT, url, schema).await;
    assert_eq!(status, 201, "{body}");
    // A field through the copy, and one while the copy is away for longer
    // than there is log.
    write(&b_url, "first").await;
    let _ = b.shutdown().await;
    for i in 0..30 {
        write(&a_url, &format!("many-{i}")).await;
    }
    a.engine().snapshot().unwrap();
    let b = start(dir_b.path(), "b", &addr_b, format!("a={a_url}")).await;
    write(&a_url, "last").await;
    soon("b caught up", async || {
        let stream = a.engine().log_streams("posts").unwrap().remove(0);
        let end = a.engine().feeds("posts", &b_url, &stream).unwrap().end;
        let at = b.engine().copies_at("posts", "a", &stream).unwrap();
        at.get(&0).is_some_and(|copy| copy.next == end)
    })
    .await;

    // Nobody without a grant can feed a copy.
    for path in ["_replicate", "_fields", "_copy/0/x", "_copy/0/x/_install"] {
        let path = format!("/_internal/posts/{path}");
        let (status, _) = post_as(&b_url, &path, json!({}), "nobody", "nobody-pw").await;
        assert_eq!(status, 403, "{path}");
    }

    let _ = a.shutdown().await;
    b.engine().take_over_shards("posts", None).unwrap();
    for id in ["first", "many-0", "many-29", "last"] {
        let url = format!("{b_url}/posts/_doc/{id}");
        let (status, body) = ask(reqwest::Method::GET, url, Value::Null).await;
        assert_eq!(status, 200, "{id}: {body}");
    }
    let _ = b.shutdown().await;
}

/// What one push carries is bounded in events, and an event can be large.
#[tokio::test]
async fn large_documents_reach_the_copy() {
    let (a_url, b_url, a, b, _da, _db) =
        start_pair(json!([["a", "b"], ["a", "b"], ["a", "b"], ["a", "b"]])).await;
    let title = "word ".repeat(200_000);
    let lines: Vec<Value> = (0..12)
        .map(|i| {
            let doc = json!({"id": format!("{i}"), "tenant": "t0", "title": title});
            json!({"op": "index", "doc": doc})
        })
        .collect();
    let (status, body) = bulk(&a_url, "posts", &lines).await;
    assert_eq!(
        status,
        200,
        "{}",
        body.to_string().chars().take(300).collect::<String>()
    );
    assert_eq!(body["errors"], false);
    let _ = a.shutdown().await;
    post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(total(&b_url).await, 12);
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn promotion_is_refused_while_the_leader_is_alive() {
    // The split-brain case, and the only reason this route checks anything
    // the engine does not: two leaders both taking writes diverge, and no
    // merge afterwards can tell which of two conflicting documents was
    // meant to win.
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "a post").await;

    let (status, body) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(
        status, 409,
        "promoting beside a leader that answers must be refused: {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("force"),
        "the refusal should say how to override it when the caller knows better: {body}"
    );

    // a still leads, so b still refuses writes to a's shards.
    let stranded: Vec<String> = all_tenants()
        .into_iter()
        .filter(|t| primary_of_tenant(t) == "a")
        .collect();
    let (status, _) = write_one(&b_url, &stranded[0], "forwarded, not stolen").await;
    assert_eq!(
        status, 200,
        "a write to a live leader is forwarded as before"
    );

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

#[tokio::test]
async fn promoting_twice_changes_nothing_the_second_time() {
    // An operator or a controller will retry. A retry that promoted again
    // would rotate the copy order a second time and hand leadership to a
    // third node nobody chose.
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    write_tenants(&a_url, &all_tenants(), "a post").await;
    let _ = a.shutdown().await;

    let (status, first) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["promoted"].as_array().map(Vec::len), Some(2));

    let (status, second) = post(&b_url, "/v1/_cluster/promote", json!({"index": "posts"})).await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(
        second["promoted"].as_array().map(Vec::len),
        Some(0),
        "the second promotion should move nothing: {second}"
    );
    assert_eq!(
        second["skipped"].as_array().map(Vec::len),
        Some(4),
        "and should say why about every shard: {second}"
    );

    let _ = b.shutdown().await;
}

#[tokio::test]
async fn a_routed_search_is_answered_without_the_other_node() {
    // A routing key names one shard. When that shard is here, the answer is
    // here, and the other node has nothing to add.
    //
    // This used to scatter anyway: the handler asked only whether the index
    // was distributed and never whether the request named a shard, so every
    // search in a cluster failed whenever any node was down -- including the
    // ones whose data was entirely on the node that was asked. The comment
    // above the condition said "no routing key" while the condition itself
    // did not test for one.
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    c.fill(|_, _| "a post".to_string()).await;

    let mine = c.by_node["a"].clone();
    let theirs = c.by_node["b"].clone();
    assert!(
        !mine.is_empty() && !theirs.is_empty(),
        "the placement must straddle both nodes, or this proves nothing"
    );

    let _ = c.b.shutdown().await;

    // Node b is gone. A search routed to a tenant on a is answerable.
    for tenant in &mine {
        let (status, body) = post(
            &c.a_url,
            &format!("/v1/indices/posts/_search?routing={tenant}"),
            json!({"query": {"type": "match_all"}, "size": 20}),
        )
        .await;
        assert_eq!(
            status, 200,
            "routed to `{tenant}`, whose shard is on the node we asked: {body}"
        );
        let hits = body["hits"].as_array().map(Vec::len).unwrap_or(0);
        assert!(
            hits > 0,
            "routed search for `{tenant}` found nothing: {body}"
        );
    }

    // One routed to the node that is gone still refuses, because its
    // documents really are unreachable. Answering 200 with nothing would be
    // the lie this whole engine is built not to tell.
    let gone = &theirs[0];
    let (status, _) = post(
        &c.a_url,
        &format!("/v1/indices/posts/_search?routing={gone}"),
        json!({"query": {"type": "match_all"}, "size": 20}),
    )
    .await;
    assert_eq!(
        status, 500,
        "a search for a shard on the stopped node must not look fine"
    );

    let _ = c.a.shutdown().await;
}

#[tokio::test]
async fn an_elasticsearch_bulk_is_split_across_nodes_like_the_native_one() {
    // The native `_bulk` sorted a batch by owning node; this one refused,
    // per item, with "forwarding between nodes is not built yet". A sharded
    // index therefore worked through one API and appeared broken through
    // the other -- and the other is the one people arrive on, because it is
    // the Elasticsearch-compatible surface that makes migrating possible.
    let c = Cluster::start(["a", "a", "b", "b"]).await;

    let on_a = c.by_node["a"].clone();
    let on_b = c.by_node["b"].clone();
    assert!(!on_a.is_empty() && !on_b.is_empty(), "need both nodes used");

    // One batch, sent to node a, carrying documents for both nodes.
    let mut ndjson = String::new();
    let everything: Vec<String> = on_a.iter().chain(on_b.iter()).cloned().collect();
    for tenant in &everything {
        ndjson.push_str(&format!(
            "{}\n{}\n",
            json!({"index": {"_index": "posts", "_id": tenant}}),
            json!({"id": tenant, "tenant": tenant, "title": "written in one batch"})
        ));
    }
    let res = reqwest::Client::new()
        .post(format!("{}/posts/_bulk?refresh=true", c.a_url))
        .header("content-type", "application/x-ndjson")
        .body(ndjson)
        .send()
        .await
        .expect("the bulk request");
    assert_eq!(res.status().as_u16(), 200);
    let body: Value = res.json().await.expect("a bulk response");
    assert_eq!(
        body["errors"], false,
        "every line should have reached a node that could apply it: {body}"
    );
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(everything.len())
    );

    // Each document is really on the node that owns its shard, which a
    // routed search proves because a routed search asks exactly one node.
    for tenant in &everything {
        let (status, found) = post(
            &c.a_url,
            &format!("/v1/indices/posts/_search?routing={tenant}"),
            json!({"query": {"type": "term", "field": "id", "value": tenant}, "size": 1}),
        )
        .await;
        assert_eq!(status, 200, "looking for `{tenant}`: {found}");
        assert_eq!(
            found["hits"].as_array().map(Vec::len),
            Some(1),
            "`{tenant}` was accepted by the batch but is not on its shard: {found}"
        );
    }

    c.stop().await;
}

/// Every aggregation, sorted page and count over an index split between two
/// nodes, against the same documents on one.
///
/// Aggregations used to come back empty with a 200: each node computed its own
/// and the coordinator merged only the hits. Sorting and counting were refused.
#[tokio::test]
async fn aggregations_sorting_and_counts_span_nodes() {
    let (a_url, b_url, a, b, _da, _db) = start_pair(split()).await;
    let mut whole = schema(["a"; 4]);
    whole.as_object_mut().unwrap().remove("shard_nodes");
    whole["shards"] = json!(1);
    let dir = tempfile::tempdir().unwrap();
    let one = wagon_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .expect("a single node starts");
    let one_url = format!("http://{}", one.addr);
    let (status, body) = put(&one_url, "/v1/indices/posts", whole).await;
    assert_eq!(status, 201, "{body}");

    let lines: Vec<Value> = (0..200)
        .map(|n| {
            json!({"op": "index", "doc": {
                "id": format!("p{n:03}"),
                "tenant": format!("t{}", (n * n) % 8),
                "title": if n % 3 == 0 { "rust and more rust" } else { "a post about rust" },
                "at": n * 3_600_000,
            }})
        })
        .collect();
    for base in [&a_url, &one_url] {
        let (_, body) = bulk(base, "posts", &lines).await;
        assert_eq!(body["errors"], false, "{body}");
    }
    let _ = post(&b_url, "/v1/indices/posts/_refresh", json!({})).await;

    let searches = [
        // `size` under the number of tenants: the case a merge of finished
        // results gets wrong.
        json!({"size": 0, "aggs": {
            "tenants": {"terms": {"field": "tenant", "size": 3}, "aggs": {
                "best": {"top_hits": {"size": 2}}}},
            "distinct": {"cardinality": {"field": "id"}},
            "rusty": {"filter": {"match": {"title": "more"}}, "aggs": {
                "n": {"value_count": {"field": "id"}}}},
        }}),
        json!({"size": 0, "aggs": {
            "days": {"date_histogram": {"field": "at", "fixed_interval": "1d"}, "aggs": {
                "tenants": {"terms": {"field": "tenant", "size": 2}},
                "last": {"max": {"field": "at"}}}},
            "halves": {"range": {"field": "at", "ranges": [{"to": 1e8}, {"from": 1e8}]}, "aggs": {
                "best": {"top_hits": {"size": 2}}}},
        }}),
        json!({"size": 9, "from": 4, "sort": [{"tenant": "desc"}, {"_id": "asc"}]}),
        json!({"size": 9, "sort": [{"tenant": "asc"}, {"_id": "desc"}],
               "search_after": ["t1", "p100"]}),
        json!({"size": 200, "query": {"match": {"title": "rust"}},
               "sort": [{"_score": "desc"}, {"_id": "asc"}]}),
        json!({"size": 5, "sort": [{"_id": "asc"}],
               "post_filter": {"term": {"tenant": "t4"}},
               "aggs": {"tenants": {"terms": {"field": "tenant"}}}}),
    ];
    for search in &searches {
        let (status, want) = post(&one_url, "/posts/_search", search.clone()).await;
        assert_eq!(status, 200, "{search}: {want}");
        for base in [&a_url, &b_url] {
            let (status, got) = post(base, "/posts/_search", search.clone()).await;
            assert_eq!(status, 200, "{search}: {got}");
            assert_eq!(got["hits"], want["hits"], "{search}");
            assert_eq!(got["aggregations"], want["aggregations"], "{search}");
        }
    }

    let query = json!({"query": {"match": {"title": "more"}}});
    for base in [&one_url, &a_url, &b_url] {
        let (status, got) = post(base, "/posts/_count", query.clone()).await;
        assert_eq!((status, &got["count"]), (200, &json!(67)), "{base}: {got}");
        // A request that is wrong is the caller's to fix, whichever node
        // noticed, and not a node that failed to answer.
        let bad = json!({"sort": [{"tenant": "asc"}], "search_after": [4]});
        let (status, got) = post(base, "/posts/_search", bad).await;
        assert_eq!(status, 400, "{base}: {got}");
    }

    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
    let _ = one.shutdown().await;
}

/// A document sent without an id gets one before it is placed, because on an
/// index with no routing field the id is what places it.
#[tokio::test]
async fn documents_without_ids_are_named_and_then_placed() {
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    let mut by_id = schema(["a", "a", "b", "b"]);
    by_id.as_object_mut().unwrap().remove("routing_field");
    let (status, body) = put(&c.a_url, "/v1/indices/logs", by_id).await;
    assert_eq!(status, 201, "{body}");

    let line = "{\"index\":{}}\n{\"title\":\"no id\"}\n";
    let res = reqwest::Client::new()
        .post(format!("{}/logs/_bulk?refresh=true", c.a_url))
        .header("content-type", "application/x-ndjson")
        .body(line.repeat(40))
        .send()
        .await
        .unwrap();
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["errors"], false, "{body}");
    let mut ids: Vec<String> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["index"]["_id"].as_str().unwrap().to_string())
        .collect();
    for base in [&c.a_url, &c.b_url].repeat(12) {
        let (status, body) = post(base, "/logs/_doc?refresh=true", json!({"title": "no id"})).await;
        assert!((200..300).contains(&status), "{body}");
        ids.push(body["_id"].as_str().unwrap().to_string());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 64, "every document has an id of its own");
    for base in [&c.a_url, &c.b_url] {
        let all = json!({"size": 100, "sort": [{"_id": "asc"}]});
        let (_, body) = post(base, "/logs/_search", all).await;
        let found: Vec<&str> = body["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_id"].as_str().unwrap())
            .collect();
        assert_eq!(found, ids, "the ids in the answers are the ids stored");
    }

    // What has to name a document still has to.
    for action in ["update", "delete"] {
        let doc = if action == "update" {
            "{\"doc\":{}}\n"
        } else {
            ""
        };
        let res = reqwest::Client::new()
            .post(format!("{}/logs/_bulk", c.a_url))
            .header("content-type", "application/x-ndjson")
            .body(format!("{{\"{action}\":{{}}}}\n{doc}"))
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        let body: Value = res.json().await.unwrap();
        assert!(
            status == 400 || body["errors"] == true,
            "{action} without an id: {status} {body}"
        );
    }
    c.stop().await;
}

async fn call(method: &str, base: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = reqwest::Client::new().request(method, format!("{base}{path}"));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let res = request.send().await.unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// A request about one document works on any node.
///
/// Only bulks and searches were forwarded, so a client talking to one node of
/// two had about half its single-document requests refused, by the id.
#[tokio::test]
async fn one_document_is_written_and_read_through_any_node() {
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    let mut by_id = schema(["a", "a", "b", "b"]);
    by_id.as_object_mut().unwrap().remove("routing_field");
    let (status, body) = put(&c.a_url, "/v1/indices/logs", by_id).await;
    assert_eq!(status, 201, "{body}");
    let (a, b) = (c.a_url.as_str(), c.b_url.as_str());

    // Enough ids that every shard gets some, and characters a path has to
    // escape, because the id travels in one.
    let ids: Vec<String> = (0..24).map(|i| format!("k {i}/é?%")).collect();
    let escape = |id: &str| {
        let mut url = reqwest::Url::parse("http://x/").unwrap();
        url.path_segments_mut().unwrap().clear().push(id);
        url.path()[1..].to_string()
    };
    for (n, id) in ids.iter().enumerate() {
        let (one, two) = if n % 2 == 0 { (a, b) } else { (b, a) };
        let e = escape(id);

        // Elasticsearch's routes.
        let doc = Some(json!({"title": "first", "tenant": "t"}));
        let (status, made) = call("PUT", one, &format!("/logs/_create/{e}"), doc.clone()).await;
        assert_eq!((status, &made["_id"]), (201, &json!(id)), "{made}");
        let (status, again) = call("PUT", two, &format!("/logs/_create/{e}"), doc).await;
        assert_eq!(status, 409, "{again}");
        assert_eq!(again["error"]["type"], "version_conflict_engine_exception");
        let path = format!("/logs/_update/{e}");
        let change = Some(json!({"doc": {"title": "second"}}));
        let (status, body) = call("POST", two, &path, change).await;
        assert_eq!(status, 200, "{body}");
        for base in [a, b] {
            let path = format!("/logs/_doc/{e}?_source=title,tenant");
            let (status, got) = call("GET", base, &path, None).await;
            assert_eq!(status, 200, "{got}");
            assert_eq!(got["_source"], json!({"title": "second", "tenant": "t"}));
        }
        // The guard travels with the write.
        let stale = made["_seq_no"].as_u64().unwrap();
        for base in [a, b] {
            let path = format!("/logs/_doc/{e}?if_seq_no={stale}&if_primary_term=1");
            let (status, body) = call("PUT", base, &path, Some(json!({"title": "x"}))).await;
            assert_eq!(status, 409, "{body}");
        }

        // The native ones.
        for base in [a, b] {
            let doc = Some(json!({"id": id, "title": "third"}));
            let (status, body) = call("POST", base, "/v1/indices/logs/_doc", doc).await;
            assert!((200..300).contains(&status), "{body}");
            let set = json!({"id": id, "ops": [{"kind": "set", "field": "tenant", "value": "u"}]});
            let (status, body) = call("POST", base, "/v1/indices/logs/_update", Some(set)).await;
            assert_eq!(status, 200, "{body}");
            let (status, got) =
                call("GET", base, &format!("/v1/indices/logs/_doc/{e}"), None).await;
            assert_eq!(status, 200, "{got}");
            assert_eq!(got["source"]["tenant"], "u", "{got}");
        }
    }

    // A page of ids comes back in the order asked for, with what is missing
    // reported as missing, whichever nodes the documents are on.
    let mut wanted = ids.clone();
    wanted.insert(5, "nobody".into());
    for base in [a, b] {
        let ask = Some(json!({"ids": wanted}));
        let (status, es) = call("POST", base, "/logs/_mget", ask.clone()).await;
        assert_eq!(status, 200, "{es}");
        let (status, native) = call("POST", base, "/v1/indices/logs/_mget", ask).await;
        assert_eq!(status, 200, "{native}");
        for (n, id) in wanted.iter().enumerate() {
            let found = json!(id != "nobody");
            assert_eq!(es["docs"][n]["_id"], json!(id));
            assert_eq!(es["docs"][n]["found"], found);
            assert_eq!(native["docs"][n]["id"], json!(id));
            assert_eq!(native["docs"][n]["found"], found);
        }
    }

    // One refresh, sent to one node, and a search finds every node's share.
    for (path, count) in [("/logs/_refresh", 24), ("/v1/indices/logs/_refresh", 25)] {
        if count == 25 {
            for base in [a, b] {
                let doc = Some(json!({"title": "late"}));
                call("PUT", base, "/logs/_doc/late", doc).await;
            }
        }
        let (status, body) = call("POST", a, path, None).await;
        assert_eq!(status, 200, "{body}");
        let (_, got) = call("GET", a, "/logs/_count", None).await;
        assert_eq!(got["count"], count, "{path}: {got}");
    }

    for (n, id) in ids.iter().enumerate() {
        let (one, two) = if n % 2 == 0 { (a, b) } else { (b, a) };
        let path = format!("/logs/_doc/{}", escape(id));
        let (status, body) = call("DELETE", one, &path, None).await;
        assert_eq!(
            (status, &body["result"]),
            (200, &json!("deleted")),
            "{body}"
        );
        let (status, body) = call("DELETE", two, &path, None).await;
        assert_eq!((status, &body["result"]), (404, &json!("not_found")));
        let (status, body) = call("GET", two, &path, None).await;
        assert_eq!((status, &body["found"]), (404, &json!(false)), "{body}");
    }
    c.stop().await;
}

/// Bulk lines sent on keep what they said: that a write is conditional, and
/// that an update is a merge.
#[tokio::test]
async fn a_forwarded_bulk_line_keeps_its_guard_and_its_update() {
    let c = Cluster::start(["a", "a", "b", "b"]).await;
    let mut by_id = schema(["a", "a", "b", "b"]);
    by_id.as_object_mut().unwrap().remove("routing_field");
    put(&c.a_url, "/v1/indices/logs", by_id).await;

    let send = |body: String| {
        let url = format!("{}/logs/_bulk", c.a_url);
        async move {
            let req = reqwest::Client::new().post(url).body(body);
            let res = req.header("content-type", "application/x-ndjson").send();
            res.await.unwrap().json::<Value>().await.unwrap()
        }
    };
    let every = |line: &dyn Fn(usize) -> String| (0..16).map(line).collect::<String>();

    let made = send(every(&|i| {
        format!("{{\"index\":{{\"_id\":\"d{i}\"}}}}\n{{\"title\":\"one\",\"tenant\":\"t\"}}\n")
    }))
    .await;
    assert_eq!(made["errors"], false, "{made}");
    let merged = send(every(&|i| {
        format!("{{\"update\":{{\"_id\":\"d{i}\"}}}}\n{{\"doc\":{{\"title\":\"two\"}}}}\n")
    }))
    .await;
    assert_eq!(merged["errors"], false, "{merged}");
    let stale = send(every(&|i| {
        let seq = &made["items"][i]["index"]["_seq_no"];
        format!(
            "{{\"index\":{{\"_id\":\"d{i}\",\"if_seq_no\":{seq},\"if_primary_term\":1}}}}\n\
             {{\"title\":\"three\"}}\n"
        )
    }))
    .await;
    for i in 0..16 {
        assert_eq!(stale["items"][i]["index"]["status"], 409, "{stale}");
        let (_, got) = call("GET", &c.a_url, &format!("/logs/_doc/d{i}"), None).await;
        assert_eq!(got["_source"]["title"], "two", "{got}");
        assert_eq!(got["_source"]["tenant"], "t", "{got}");
    }
    c.stop().await;
}

/// The same promise `a_replica_does_not_apply_a_write_of_its_own` checks for
/// the native bulk, for every other way in.
#[tokio::test]
async fn a_write_through_a_replica_reaches_the_primary_on_every_route() {
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    let mut lines = String::new();
    for t in all_tenants() {
        let doc = json!({"id": format!("n-{t}"), "tenant": t, "title": "x"});
        let (status, body) = post(&b_url, "/v1/indices/posts/_doc", doc).await;
        assert_eq!(status, 201, "{body}");
        let doc = Some(json!({"tenant": t, "title": "x"}));
        let (status, body) = call("PUT", &b_url, &format!("/posts/_doc/e-{t}"), doc).await;
        assert!((200..300).contains(&status), "{body}");
        lines.push_str(&format!(
            "{{\"index\":{{\"_id\":\"b-{t}\"}}}}\n{{\"tenant\":\"{t}\",\"title\":\"x\"}}\n"
        ));
    }
    let res = reqwest::Client::new()
        .post(format!("{b_url}/posts/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(lines)
        .send()
        .await
        .unwrap();
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["errors"], false, "{body}");

    let _ = b.shutdown().await;
    let (_, body) = call("POST", &a_url, "/posts/_refresh", None).await;
    assert_eq!(body["_shards"]["failed"], 1, "b is down: {body}");
    let (status, body) = call("GET", &a_url, "/posts/_count", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 3 * all_tenants().len(), "{body}");
    let _ = a.shutdown().await;
}

/// A word one node holds and the other does not is spelled correctly, and a
/// suggestion is as common as every node together says it is.
#[tokio::test]
async fn suggestions_are_chosen_over_every_node() {
    let (a_url, b_url, _a, _b, _da, _db) = start_pair(split()).await;
    let mut lines: Vec<Value> = (0..40)
        .map(|n| {
            json!({"op": "index", "doc": {
                "id": format!("p{n:03}"),
                "tenant": format!("t{}", n % 8),
                "title": "search engines",
            }})
        })
        .collect();
    // One document, so one shard, so one node.
    lines.push(json!({"op": "index", "doc":
        {"id": "only", "tenant": "t1", "title": "seance"}}));
    let (_, body) = bulk(&a_url, "posts", &lines).await;
    assert_eq!(body["errors"], false, "{body}");
    let _ = post(&b_url, "/v1/indices/posts/_refresh", json!({})).await;

    for base in [&a_url, &b_url] {
        let (status, body) = post(
            base,
            "/v1/indices/posts/_suggest",
            json!({"s": {"field": "title", "text": "serach seance"}}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["s"][0]["options"][0]["text"], "search", "{body}");
        assert_eq!(body["s"][0]["options"][0]["freq"], 40, "{body}");
        assert_eq!(body["s"][1]["options"], json!([]), "{body}");
    }
}

/// A copy may be behind its leader. Asked for a document, the node holding it
/// used to answer from it, and missed a write that a search at the same node
/// found.
#[tokio::test]
async fn a_document_is_read_from_the_leader_and_from_a_copy_without_it() {
    let (a_url, b_url, a, b, _da, _db) = start_pair(mirrored()).await;
    let schema = json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "title", "type": "keyword", "fast": true}
        ],
        "counters": [{"name": "likes", "type": "i64", "default": 0}],
        "shard_nodes": [["a", "b"]],
    });
    let (status, body) = put(&a_url, "/v1/indices/things", schema).await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = put(
        &a_url,
        "/things/_doc/x?refresh=true",
        json!({"title": "old"}),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    // Past the part of the server that sends a write on, so that only the
    // leader has it.
    for op in [
        json!({"op": "index", "doc": {"id": "x", "title": "new"}}),
        json!({"op": "counters", "id": "x", "ops": [{"kind": "incr", "name": "likes", "by": 1}]}),
    ] {
        let op = serde_json::from_value(op).unwrap();
        a.engine().apply("things", op).unwrap();
    }
    a.engine().refresh("things").unwrap();

    // Everything that names one document or one shard, asked of `b`.
    let read = async || {
        let (_, native) = get_json(&b_url, "/v1/indices/things/_doc/x").await;
        let (_, es) = get_json(&b_url, "/things/_doc/x").await;
        let (_, many) = post(&b_url, "/v1/indices/things/_mget", json!({"ids": ["x"]})).await;
        let (_, es_many) = post(&b_url, "/things/_mget", json!({"ids": ["x"]})).await;
        let all = json!({"query": {"type": "match_all"}});
        let path = "/v1/indices/things/_search?routing=x";
        let (_, routed) = post(&b_url, path, all).await;
        let (_, counters) = get_json(&b_url, "/v1/indices/things/_counters/x").await;
        [
            native["source"]["title"].clone(),
            es["_source"]["title"].clone(),
            many["docs"][0]["source"]["title"].clone(),
            es_many["docs"][0]["_source"]["title"].clone(),
            routed["hits"][0]["source"]["title"].clone(),
            counters["counters"]["likes"].clone(),
        ]
    };
    let new = json!("new");
    assert_eq!(
        json!(read().await),
        json!([new, new, new, new, new, 1]),
        "with the leader up"
    );

    // Whatever the copy has by now is better than nothing.
    let _ = a.shutdown().await;
    for title in &read().await[..5] {
        assert!(title.is_string(), "without the leader: {title}");
    }
    let _ = b.shutdown().await;
}
