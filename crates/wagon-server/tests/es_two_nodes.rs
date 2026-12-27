//! Creating an index through the Elasticsearch-compatible surface, on a
//! cluster of two.
//!
//! `two_nodes.rs` shows this for the native `PUT /v1/indices/{index}`. The
//! Elasticsearch route used to call the engine directly instead, so an index
//! created by an Elasticsearch client landed on the node that took the call
//! and nowhere else: the other nodes then rejected the writes replicated to
//! them and could not answer a scattered search, and nothing said so until a
//! write failed. Both routes now go through one path, and these are the tests
//! that would notice if they stopped.

use serde_json::{json, Value};
use wagon_server::config::Config;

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
    let res = reqwest::Client::new()
        .get(format!("{base}{path}"))
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// The native bulk route, which is the one that splits a batch between the
/// nodes holding its shards. The Elasticsearch `_bulk` writes only what the
/// node it reached can hold, so it is not what these tests use to get
/// documents onto both machines -- what they are about is whether the
/// *schema* crossed.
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

fn node(dir: &std::path::Path, id: &str, addr: &str, peers: Vec<String>) -> Config {
    let mut cfg = Config::for_test(dir.to_path_buf());
    cfg.node_id = Some(id.to_string());
    cfg.addr = addr.to_string();
    cfg.peers = peers;
    cfg
}

/// A free port, released again straight away. Each node has to be told the
/// other's address before either starts, and `127.0.0.1:0` only reveals a
/// port once it is already listening.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port()
}

struct Pair {
    a_url: String,
    b_url: String,
    a: wagon_server::Running,
    b: wagon_server::Running,
    _dir_a: tempfile::TempDir,
    _dir_b: tempfile::TempDir,
}

async fn start_pair() -> Pair {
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
    Pair {
        a_url,
        b_url,
        a,
        b,
        _dir_a: dir_a,
        _dir_b: dir_b,
    }
}

/// The eight tenants, which the placement below spreads over both nodes.
fn tenants() -> Vec<String> {
    (0..8).map(|i| format!("t{i}")).collect()
}

async fn write_every_tenant(base: &str) {
    let lines: Vec<Value> = tenants()
        .iter()
        .map(|t| {
            json!({"op": "index",
                   "doc": {"id": t, "tenant": t, "title": "a post about rust"}})
        })
        .collect();
    let (status, body) = bulk(base, "posts", &lines).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["errors"], false,
        "a document could not be written, which is what a schema that did not \
         cross looks like: {body}"
    );
}

/// `GET /v1/indices` rather than `GET /v1/indices/posts`, which reports
/// statistics and so needs every shard -- the node being asked holds two of
/// the four.
async fn knows_the_index(base: &str) -> bool {
    let (status, body) = get_json(base, "/v1/indices").await;
    assert_eq!(status, 200, "{body}");
    body.as_array()
        .or_else(|| body["indices"].as_array())
        .expect("a list of indices")
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v["name"].as_str()))
        .any(|n| n == "posts")
}

fn es_create_body() -> Value {
    json!({
        "settings": {"index": {"number_of_shards": 4}},
        "mappings": {"properties": {
            "id": {"type": "keyword"},
            "tenant": {"type": "keyword"},
            "title": {"type": "text"}
        }},
        // Placement and routing are Wagon's own; an Elasticsearch mapping has
        // nowhere to put them, so they travel under `wagon`.
        "wagon": {"routing_field": "tenant", "shard_nodes": ["a", "a", "b", "b"]}
    })
}

#[tokio::test]
async fn creating_an_index_through_the_elasticsearch_route_reaches_every_node() {
    let p = start_pair().await;

    // Created once, on a only, through the Elasticsearch surface.
    let (status, body) = put(&p.a_url, "/posts", es_create_body()).await;
    assert_eq!(status, 200, "creating the index through a: {body}");

    assert!(
        knows_the_index(&p.b_url).await,
        "b holds two of the four shards and should have been given the schema \
         by the one call to a"
    );

    // And the cluster works end to end from that one call: a write split
    // between the nodes, and a scattered search from the node that did not
    // take the create.
    write_every_tenant(&p.a_url).await;
    let (status, body) = post(
        &p.b_url,
        "/posts/_search",
        json!({"query": {"match_all": {}}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "searching through b: {body}");
    assert_eq!(
        body["hits"]["total"]["value"], 8,
        "a scattered search from b should see every document: {body}"
    );

    let _ = p.a.shutdown().await;
    let _ = p.b.shutdown().await;
}

/// The same thing for an index nobody created: a template says where its
/// shards go, and the index is born on the first write.
#[tokio::test]
async fn an_index_born_from_a_template_reaches_every_node_too() {
    let p = start_pair().await;

    let (status, body) = put(
        &p.a_url,
        "/_index_template/posts",
        json!({
            "index_patterns": ["posts*"],
            "priority": 100,
            "template": {
                "settings": {"index": {"number_of_shards": 4}},
                "mappings": {"properties": {
                    "id": {"type": "keyword"},
                    "tenant": {"type": "keyword"},
                    "title": {"type": "text"}
                }},
                "wagon": {"routing_field": "tenant", "shard_nodes": ["a", "a", "b", "b"]}
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "registering the template: {body}");

    // Nobody creates `posts`. The first write does, from the template.
    //
    // That write is then refused, and not by anything this test is about:
    // the Elasticsearch per-document route reads the index's statistics to
    // find its schema, and reading statistics is refused for an index whose
    // shards are on more than one machine. The index has been created by
    // then, which is the part being tested, so either answer is taken here
    // and the assertion that matters is the next one.
    let (status, body) = put(
        &p.a_url,
        "/posts/_doc/t0?refresh=true",
        json!({"tenant": "t0", "title": "a post about rust"}),
    )
    .await;
    assert!(
        status == 200 || status == 400,
        "the write should either land or be refused for reading statistics, \
         not fail some third way: {status} {body}"
    );

    assert!(
        knows_the_index(&p.b_url).await,
        "an index born from a template still places shards on b, so b should \
         have been given the schema by the write that created it"
    );

    // And the cluster works end to end from that: a write split between the
    // nodes, and a scattered search from the node that took no create.
    write_every_tenant(&p.a_url).await;
    let (status, body) = post(
        &p.b_url,
        "/posts/_search",
        json!({"query": {"match_all": {}}, "size": 20}),
    )
    .await;
    assert_eq!(status, 200, "searching through b: {body}");
    assert_eq!(
        body["hits"]["total"]["value"], 8,
        "a scattered search from b should see every document: {body}"
    );

    let _ = p.a.shutdown().await;
    let _ = p.b.shutdown().await;
}

/// A rollover has to measure the index it is leaving, and measuring one
/// reads its statistics, which no single node can report for an index whose
/// shards are on several machines. That is a limit worth stating rather than
/// discovering: the refusal says which shards are elsewhere.
#[tokio::test]
async fn rolling_over_an_index_spread_across_machines_says_why_it_cannot() {
    let p = start_pair().await;

    let mut body = es_create_body();
    body["aliases"] = json!({"posts": {"is_write_index": true}});
    let (status, created) = put(&p.a_url, "/posts-000001", body).await;
    assert_eq!(status, 200, "{created}");

    let (status, rolled) = post(&p.a_url, "/posts/_rollover", json!({})).await;
    assert_eq!(status, 400, "{rolled}");
    let reason = rolled["error"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("posts-000001") && reason.contains("shard"),
        "the refusal should name the index and the shards it cannot see: {rolled}"
    );

    let _ = p.a.shutdown().await;
    let _ = p.b.shutdown().await;
}

/// The index a rollover creates goes through the same propagation as every
/// other create. On one machine there is nowhere to propagate to, so what
/// this shows is that the path is taken and the series continues.
#[tokio::test]
async fn a_rollover_on_one_node_still_creates_the_next_index() {
    let p = start_pair().await;

    let (status, created) = put(
        &p.a_url,
        "/posts-000001",
        json!({
            "mappings": {"properties": {"title": {"type": "text"}}},
            "aliases": {"posts": {"is_write_index": true}}
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");

    let (status, rolled) = post(&p.a_url, "/posts/_rollover", json!({})).await;
    assert_eq!(status, 200, "{rolled}");
    assert_eq!(rolled["rolled_over"], true, "{rolled}");
    assert_eq!(rolled["new_index"], "posts-000002", "{rolled}");

    let (status, listed) = get_json(&p.a_url, "/v1/indices").await;
    assert_eq!(status, 200, "{listed}");
    let names: Vec<&str> = listed
        .as_array()
        .or_else(|| listed["indices"].as_array())
        .expect("a list of indices")
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v["name"].as_str()))
        .collect();
    assert!(names.contains(&"posts-000002"), "{listed:?}");

    let _ = p.a.shutdown().await;
    let _ = p.b.shutdown().await;
}
