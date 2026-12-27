//! Moving a shard between nodes, over real sockets.
//!
//! Everything here goes through HTTP against a node's base URL and nothing
//! reaches into another node's memory, so the same tests describe two
//! processes on one machine and two machines on a network. Set
//! `WAGON_RELOCATE_NODES=a=http://host-a:8080,b=http://host-b:8080` and they
//! run against those instead of starting anything -- which is how this is
//! meant to be checked on real hardware, because a move that only works
//! over loopback is a move that does not work.
//!
//! The one thing that cannot be asked over HTTP is "is there a half-copied
//! shard on the target's disk", and the two places that matters look at the
//! filesystem only when the nodes are this process's own. Those assertions
//! are skipped, loudly, against remote nodes.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wagon_api::engine::Engine;
use wagon_api::{AppState, EngineOptions, TantivyEngine};

// ------------------------------------------------------------- harness ---

/// One node under test: where to reach it, and -- when this process
/// started it -- where its files are.
struct Node {
    id: String,
    url: String,
    dir: Option<PathBuf>,
    /// Kept so the engine and its temporary directory outlive the server.
    _keep: Option<(Arc<TantivyEngine>, tempfile::TempDir)>,
}

impl Node {
    /// This node's data directory, or `None` when it is not this
    /// process's: an assertion about files can only be made about files
    /// this test can see.
    fn data_dir(&self) -> Option<&PathBuf> {
        self.dir.as_ref()
    }
}

/// A free port, released again straight away. Same trick as
/// `wagon-server/tests/two_nodes.rs`: each node has to know the others'
/// addresses before any of them starts.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port()
}

/// Nodes given by the environment, for a run against real machines.
fn configured_nodes() -> Option<Vec<(String, String)>> {
    let raw = std::env::var("WAGON_RELOCATE_NODES").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    Some(
        raw.split(',')
            .filter_map(|pair| pair.split_once('='))
            .map(|(id, url)| (id.trim().to_string(), url.trim_end_matches('/').to_string()))
            .collect(),
    )
}

/// Start `ids.len()` nodes, each knowing all the others, and hand back
/// their base URLs.
async fn cluster(ids: &[&str]) -> Vec<Node> {
    if let Some(given) = configured_nodes() {
        assert!(
            given.len() >= ids.len(),
            "WAGON_RELOCATE_NODES names {} node(s) and this test wants {}",
            given.len(),
            ids.len()
        );
        return given
            .into_iter()
            .take(ids.len())
            .map(|(id, url)| Node {
                id,
                url,
                dir: None,
                _keep: None,
            })
            .collect();
    }

    let ports: Vec<u16> = ids.iter().map(|_| free_port()).collect();
    let urls: Vec<String> = ports
        .iter()
        .map(|p| format!("http://127.0.0.1:{p}"))
        .collect();

    let mut nodes = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let peers: BTreeMap<String, String> = ids
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(j, other)| ((*other).to_string(), urls[j].clone()))
            .collect();
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Arc::new(
            TantivyEngine::open(EngineOptions {
                data_dir: dir.path().to_path_buf(),
                node_id: (*id).to_string(),
                peers,
                // No background snapshots: a move takes its own, and a
                // scheduler firing underneath one would make the test's
                // timing part of its result.
                snapshot_interval: None,
                ..Default::default()
            })
            .expect("open engine"),
        );
        let state = AppState::new(engine.clone() as Arc<dyn Engine>);
        let app = wagon_api::api_router(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", ports[i]))
            .await
            .expect("bind");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        nodes.push(Node {
            id: (*id).to_string(),
            url: urls[i].clone(),
            dir: Some(dir.path().to_path_buf()),
            _keep: Some((engine, dir)),
        });
    }
    // Each has to be answering before the first request, or a test fails on
    // a race with its own setup.
    for node in &nodes {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if get(&node.url, "/healthz").await.0 == 200 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    nodes
}

async fn send(method: &str, url: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::new();
    let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
    let mut req = client.request(m, format!("{url}{path}"));
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.expect("request");
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, json)
}

async fn post(url: &str, path: &str, body: Value) -> (u16, Value) {
    send("POST", url, path, Some(body)).await
}

async fn put(url: &str, path: &str, body: Value) -> (u16, Value) {
    send("PUT", url, path, Some(body)).await
}

async fn get(url: &str, path: &str) -> (u16, Value) {
    send("GET", url, path, None).await
}

// ----------------------------------------------------------- the index ---

/// A unique index name per run, so a test driven against real nodes does
/// not collide with the last run's leftovers.
fn index_name(tag: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("reloc-{tag}-{n}")
}

fn schema(shards: usize, nodes: Value) -> Value {
    json!({
        "fields": [
            {"name": "id", "type": "keyword", "fast": true},
            {"name": "body", "type": "text"}
        ],
        "commit_interval_ms": 50,
        "shards": shards,
        "shard_nodes": nodes,
    })
}

/// Index `count` documents through `url`, each visible before the next.
async fn fill(url: &str, index: &str, count: usize) {
    let lines: String = (0..count)
        .map(|i| {
            format!(
                "{}\n",
                json!({"op": "index", "doc": {"id": format!("d{i:04}"), "body": "alpha beta"}})
            )
        })
        .collect();
    let res = reqwest::Client::new()
        .post(format!("{url}/v1/indices/{index}/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(lines)
        .send()
        .await
        .expect("bulk");
    let status = res.status().as_u16();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    assert_eq!(status, 200, "filling the index: {body}");
    let errors = body["items"]
        .as_array()
        .map(|items| items.iter().filter(|i| i.get("error").is_some()).count())
        .unwrap_or(0);
    assert_eq!(errors, 0, "some documents were refused: {body}");
}

/// How many documents a search through `url` finds. Panics with the body
/// on anything but a 200, because a partial answer is refused by default
/// and so a non-200 here is the interesting outcome, not a flake.
async fn total(url: &str, index: &str) -> u64 {
    let (status, body) = count_at(url, index).await;
    assert_eq!(status, 200, "searching {index} on {url}: {body}");
    body["total"].as_u64().expect("a total")
}

async fn count_at(url: &str, index: &str) -> (u16, Value) {
    post(
        url,
        &format!("/v1/indices/{index}/_search"),
        json!({"query": {"type": "match_all"}, "size": 0, "track_total_hits": true}),
    )
    .await
}

/// Where each node thinks every shard of `index` is, as that node sees it.
async fn placement_seen_by(url: &str, index: &str) -> BTreeMap<usize, Vec<String>> {
    let (status, body) = get(url, "/_cat/shards?format=json").await;
    assert_eq!(status, 200, "_cat/shards on {url}: {body}");
    let mut out: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for row in body.as_array().cloned().unwrap_or_default() {
        if row["index"].as_str() != Some(index) {
            continue;
        }
        let shard: usize = row["shard"].as_str().unwrap().parse().unwrap();
        out.entry(shard)
            .or_default()
            .push(row["node"].as_str().unwrap().to_string());
    }
    out
}

async fn relocate(url: &str, index: &str, shard: usize, from: &str, to: &str) -> (u16, Value) {
    post(
        url,
        &format!("/v1/indices/{index}/_schema"),
        json!({"op": "relocate", "shard": shard, "from": from, "to": to}),
    )
    .await
}

// ------------------------------------------------------------- the tests --

/// The growth case: a node that did not have the index at all is given a
/// shard of it, with the documents.
#[tokio::test]
async fn a_shard_moves_to_a_node_that_did_not_have_the_index() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("grow");

    // Both shards start on `a`. `b` is a peer and holds nothing.
    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 40).await;
    assert_eq!(total(&a.url, &index).await, 40);
    let (status, _) = count_at(&b.url, &index).await;
    assert_eq!(status, 404, "b should not have the index yet");

    let (status, body) = relocate(&a.url, &index, 1, &a.id, &b.id).await;
    assert_eq!(status, 200, "relocating: {body}");
    assert!(body["files"].as_u64().unwrap() > 0, "{body}");
    assert!(body["bytes"].as_u64().unwrap() > 0, "{body}");
    assert_eq!(body["not_told"].as_array().unwrap().len(), 0, "{body}");

    // Every document is still there, whichever node is asked. Asking `b`
    // is the real check: it holds shard 1 and reaches across to `a` for
    // shard 0, so a wrong answer here is a move that lost half an index.
    assert_eq!(total(&a.url, &index).await, 40, "through the old node");
    assert_eq!(total(&b.url, &index).await, 40, "through the new node");

    // Both nodes agree where the shards are, and they agree with the move.
    for node in [a, b] {
        let seen = placement_seen_by(&node.url, &index).await;
        assert_eq!(
            seen[&0],
            vec![a.id.clone()],
            "shard 0, as {} sees it",
            node.id
        );
        assert_eq!(
            seen[&1],
            vec![b.id.clone()],
            "shard 1, as {} sees it",
            node.id
        );
    }

    // And writes work again, including to the shard that moved. Written
    // through `a`, which now has to forward the ones belonging to `b`.
    fill(&a.url, &index, 60).await;
    assert_eq!(total(&a.url, &index).await, 60);
    assert_eq!(total(&b.url, &index).await, 60);
}

/// The drain case: the last shard leaves a node, and the node lets the
/// index go rather than keeping a placement it cannot open.
#[tokio::test]
async fn draining_a_node_moves_its_last_shard_and_leaves_nothing_behind() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("drain");

    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(1, json!([a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 25).await;

    let (status, body) = relocate(&a.url, &index, 0, &a.id, &b.id).await;
    assert_eq!(status, 200, "draining: {body}");
    assert!(
        body["source"].as_str().unwrap().contains("deleted"),
        "a node that gave up its last shard should have let the index go: {body}"
    );

    assert_eq!(total(&b.url, &index).await, 25, "every document moved");
    // `a` holds none of it any more, and says so rather than answering
    // with an empty index -- which is the failure this whole module
    // exists to prevent.
    let (status, _) = count_at(&a.url, &index).await;
    assert_eq!(status, 404, "a should no longer serve the index");
    assert!(placement_seen_by(&a.url, &index).await.is_empty());
}

/// A query asked over and over while a shard moves must never answer with
/// less than the whole index.
#[tokio::test]
async fn a_query_is_served_correctly_throughout_a_move() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("reads");

    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 400).await;

    let stop = Arc::new(AtomicBool::new(false));
    let short = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(AtomicUsize::new(0));
    let failures: Arc<std::sync::Mutex<Vec<(u16, String, Instant)>>> = Arc::default();

    let reader = {
        let (url, index) = (a.url.clone(), index.clone());
        let (stop, short, asked, failures) =
            (stop.clone(), short.clone(), asked.clone(), failures.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let (status, body) = count_at(&url, &index).await;
                asked.fetch_add(1, Ordering::Relaxed);
                if status == 200 {
                    if body["total"].as_u64() != Some(400) {
                        short.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    failures.lock().unwrap().push((
                        status,
                        body["error"]["type"].as_str().unwrap_or("?").to_string(),
                        Instant::now(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };

    let (status, body) = relocate(&a.url, &index, 1, &a.id, &b.id).await;
    assert_eq!(status, 200, "relocating: {body}");
    stop.store(true, Ordering::Relaxed);
    reader.await.expect("the reader finishes");

    let asked = asked.load(Ordering::Relaxed);
    assert!(asked > 3, "the reader barely ran, so this proves nothing");

    // The invariant that matters, and the one this test exists for: never
    // a plausible wrong number. A request that failed is a request the
    // caller retries; a 200 that is missing a shard is a request the
    // caller believes.
    assert_eq!(
        short.load(Ordering::Relaxed),
        0,
        "a search answered with fewer than the whole index's documents during \
         the move: at some instant a shard had no copy anybody would read"
    );

    // What failures there are must be the one window this design does not
    // close, and no other. Adopting a placement closes an index and opens
    // it again -- `reopen_under`, which every placement change goes
    // through, promotions included -- and a search that arrives inside
    // that window is answered `index_not_found` by *that node*. The shard
    // has two copies throughout; it is the node's handle on the index that
    // is briefly gone. A 500, a timeout, or a partial result would be a
    // different and real failure, so they are not tolerated here.
    let failures = failures.lock().unwrap().clone();
    for (status, kind, _) in &failures {
        assert!(
            *status == 404 && kind == "index_not_found",
            "a search failed during the move with {status} {kind}, which is not \
             the reopen window: {failures:?}"
        );
    }
    // How *long* the window lasts is the property worth holding to, and the
    // one the documentation claims: under a second per node. Bounding the
    // share of requests that fell into it instead makes the test stricter
    // the faster the move gets -- on a quick machine the reader only gets a
    // dozen samples in, so a 20ms window is a quarter of them and the same
    // engine "fails". The span from first refusal to last is an upper bound
    // on the real total, since the per-node windows sit inside it.
    if let (Some((_, _, first)), Some((_, _, last))) = (failures.first(), failures.last()) {
        let window = last.duration_since(*first) + Duration::from_millis(5);
        assert!(
            window < Duration::from_secs(1),
            "searches were refused across {window:?}, which is past the \
             sub-second-per-node window this design admits to; {} refusals \
             out of {asked} searches",
            failures.len()
        );
    }
    assert!(
        failures.len() < asked,
        "every single search was refused, so the index was not servable at \
         any point during the move"
    );

    assert_eq!(total(&b.url, &index).await, 400);
    assert_eq!(
        total(&a.url, &index).await,
        400,
        "and the window has closed"
    );
}

/// Writes during a move are refused, in a way a client cannot mistake for
/// anything else -- and are not taken and dropped.
#[tokio::test]
async fn writes_are_refused_clearly_while_a_shard_is_being_copied() {
    let nodes = cluster(&["a", "b"]).await;
    let a = &nodes[0];
    let index = index_name("frozen");

    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 10).await;

    // Freeze by hand, which is the first step of a move, so that the
    // window can be looked at instead of raced with.
    let token = "test-freeze";
    let (status, manifest) = post(
        &a.url,
        &format!("/v1/indices/{index}/_schema"),
        json!({"op": "prepare", "shard": 1, "token": token}),
    )
    .await;
    assert_eq!(status, 200, "preparing: {manifest}");

    for (what, body) in [
        (
            "a document",
            json!({"id": "during-the-move", "body": "alpha"}),
        ),
        ("another document", json!({"id": "d0001", "body": "beta"})),
    ] {
        let (status, refused) = post(
            &a.url,
            &format!("/v1/indices/{index}/_doc?refresh=true"),
            body,
        )
        .await;
        assert_eq!(status, 409, "{what} should be refused: {refused}");
        assert_eq!(
            refused["error"]["type"].as_str(),
            Some("not_leader"),
            "the refusal has to carry the discriminant that means `send this \
             somewhere else`, not one that means `re-read the document`: {refused}"
        );
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("being moved"), "{message}");
        assert!(
            message.contains("accepted and dropped"),
            "the refusal has to promise the write was not taken, or a client \
             cannot tell a refusal from a loss: {message}"
        );
    }

    // Refused means refused: the document is not in the index.
    assert_eq!(
        total(&a.url, &index).await,
        10,
        "a refused write was applied"
    );

    // Bulk too, through both surfaces, because a write that slipped
    // through one of them would be the one that was lost.
    let res = reqwest::Client::new()
        .post(format!("{}/v1/indices/{index}/_bulk?refresh=true", a.url))
        .header("content-type", "application/x-ndjson")
        .body(format!(
            "{}\n",
            json!({"op": "index", "doc": {"id": "bulk-during", "body": "x"}})
        ))
        .send()
        .await
        .expect("bulk");
    assert_eq!(res.status().as_u16(), 409, "bulk should be refused too");

    // Let it go, and writes flow again.
    let (status, released) = post(
        &a.url,
        &format!("/v1/indices/{index}/_schema"),
        json!({"op": "release", "token": token}),
    )
    .await;
    assert_eq!(status, 200, "releasing: {released}");

    let (status, body) = post(
        &a.url,
        &format!("/v1/indices/{index}/_doc?refresh=true"),
        json!({"id": "after-the-move", "body": "alpha"}),
    )
    .await;
    assert_eq!(status, 201, "a write after the release: {body}");
    assert_eq!(total(&a.url, &index).await, 11);
}

/// A transfer that does not arrive whole leaves the target holding
/// nothing, the placement unchanged, and the cluster able to try again.
#[tokio::test]
async fn a_move_interrupted_partway_leaves_no_half_shard() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("broken");

    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 30).await;

    let token = "test-broken";
    let (status, mut manifest) = post(
        &a.url,
        &format!("/v1/indices/{index}/_schema"),
        json!({"op": "prepare", "shard": 1, "token": token}),
    )
    .await;
    assert_eq!(status, 200, "preparing: {manifest}");

    // The transfer goes wrong in the way a half-written file goes wrong:
    // the bytes that arrive are not the bytes that were sent. Doctoring
    // the manifest is how that is produced on demand -- the target will
    // fetch the real file and find it does not match what it was promised,
    // which is exactly what a truncated or corrupted transfer looks like
    // from the receiving end.
    let files = manifest["files"].as_array_mut().expect("files");
    assert!(files.len() > 1, "a snapshot should be several files");
    files[0]["sha256"] = json!("0".repeat(64));

    let next_schema = {
        let mut s = schema(2, json!([[a.id], [b.id]]));
        s["name"] = json!(index);
        s["id_field"] = json!("id");
        s
    };
    let (status, refused) = post(
        &b.url,
        &format!("/v1/indices/{index}/_schema"),
        json!({
            "op": "install", "shard": 1, "token": token, "from": a.id,
            "manifest": manifest, "schema": next_schema,
        }),
    )
    .await;
    assert!(
        (400..600).contains(&status),
        "an install of a shard that does not match its manifest must fail: \
         {status} {refused}"
    );
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("digest") || message.contains("did not arrive whole"),
        "the refusal should say the shard did not arrive whole: {message}"
    );

    // Nothing was installed: `b` still has no index, the placement has not
    // moved, and `a` is still answering for everything.
    let (status, _) = count_at(&b.url, &index).await;
    assert_eq!(status, 404, "b took a shard it could not verify");
    let seen = placement_seen_by(&a.url, &index).await;
    assert_eq!(seen[&1], vec![a.id.clone()], "the placement moved anyway");

    // And on disk there is no snapshot for the target to restore, only --
    // at most -- a staging directory that nothing lists. Only checkable
    // when these are this process's nodes.
    if let Some(dir) = b.data_dir() {
        let snapshots = dir
            .join("indices")
            .join(&index)
            .join("shard-1")
            .join("snapshots");
        if snapshots.exists() {
            for entry in std::fs::read_dir(&snapshots).expect("read snapshots") {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    name.starts_with(wagon_snapshot::STAGING_PREFIX),
                    "a shard that failed to arrive left `{name}` where a restore \
                     would find it"
                );
            }
        }
    } else {
        eprintln!("running against configured nodes; skipping the on-disk check");
    }

    // Release the freeze the hand-driven prepare took, then do the move
    // properly. The failed attempt must not be in the way of the real one.
    let (status, _) = post(
        &a.url,
        &format!("/v1/indices/{index}/_schema"),
        json!({"op": "release", "token": token}),
    )
    .await;
    assert_eq!(status, 200);

    let (status, body) = relocate(&a.url, &index, 1, &a.id, &b.id).await;
    assert_eq!(status, 200, "the retry after a failed attempt: {body}");
    assert_eq!(total(&b.url, &index).await, 30);
    assert_eq!(total(&a.url, &index).await, 30);
}

/// Every node learns the new placement, including one that holds no part
/// of the move.
#[tokio::test]
async fn every_node_learns_where_the_shard_went() {
    let nodes = cluster(&["a", "b", "c"]).await;
    let (a, b, c) = (&nodes[0], &nodes[1], &nodes[2]);
    let index = index_name("spread");

    // Four shards: two on `a`, one on `b`, one on `c`. `b` is the
    // bystander -- it holds a shard of the index, takes no part in the
    // move, and still has to come out of it knowing where shard 1 went,
    // or a request arriving at `b` goes to the wrong node.
    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(4, json!([a.id, a.id, b.id, c.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 80).await;
    assert_eq!(total(&a.url, &index).await, 80);

    let (status, body) = relocate(&a.url, &index, 1, &a.id, &c.id).await;
    assert_eq!(status, 200, "relocating: {body}");
    assert_eq!(
        body["not_told"].as_array().unwrap().len(),
        0,
        "every node should have been told: {body}"
    );

    for node in [a, b, c] {
        let seen = placement_seen_by(&node.url, &index).await;
        assert_eq!(
            seen[&1],
            vec![c.id.clone()],
            "node {} still thinks shard 1 is elsewhere",
            node.id
        );
        assert_eq!(seen[&0], vec![a.id.clone()], "as {} sees it", node.id);
        assert_eq!(seen[&2], vec![b.id.clone()], "as {} sees it", node.id);
        assert_eq!(seen[&3], vec![c.id.clone()], "as {} sees it", node.id);
    }

    // And the index still reads whole from all three.
    for node in [a, b, c] {
        assert_eq!(total(&node.url, &index).await, 80, "through {}", node.id);
    }
}

/// The refusals that stop a move being asked for in a way that cannot work.
#[tokio::test]
async fn a_move_that_cannot_work_is_refused_before_anything_is_copied() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("refusals");

    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 5).await;

    for (what, shard, from, to, expect) in [
        (
            "a shard that does not exist",
            9,
            a.id.as_str(),
            b.id.as_str(),
            "no shard 9",
        ),
        (
            "a source that does not hold it",
            0,
            b.id.as_str(),
            a.id.as_str(),
            "holds no copy",
        ),
        (
            "a node that is not a peer",
            0,
            a.id.as_str(),
            "nowhere",
            "not one of this node's peers",
        ),
        (
            "a move to where it already is",
            0,
            a.id.as_str(),
            a.id.as_str(),
            "already on node",
        ),
    ] {
        let (status, body) = relocate(&a.url, &index, shard, from, to).await;
        assert_eq!(status, 400, "{what}: {body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(expect), "{what}: {message}");
    }

    // Nothing was frozen by any of those, so writes still work.
    let (status, body) = post(
        &a.url,
        &format!("/v1/indices/{index}/_doc?refresh=true"),
        json!({"id": "still-writable", "body": "alpha"}),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(total(&a.url, &index).await, 6);
}

/// Two moves asked for at once each start from the placement as it is. If both
/// ran, each would write one without the other's change in it, and the shard
/// whose move was forgotten would be led again by the node that gave it up.
#[tokio::test]
async fn two_moves_at_once_do_not_undo_each_other() {
    let nodes = cluster(&["a", "b", "c"]).await;
    let (a, b, c) = (&nodes[0], &nodes[1], &nodes[2]);
    for round in 0..10 {
        let index = index_name("both");
        let (status, body) = put(
            &a.url,
            &format!("/v1/indices/{index}"),
            schema(4, json!([a.id, b.id, a.id, b.id])),
        )
        .await;
        assert_eq!(status, 201, "creating the index: {body}");
        fill(&a.url, &index, 200).await;
        // Which one gets to its last step first is what differs.
        let later = async {
            tokio::time::sleep(Duration::from_millis(round * 5)).await;
            relocate(&a.url, &index, 0, &a.id, &c.id).await
        };
        let (one, two) = tokio::join!(later, relocate(&b.url, &index, 1, &b.id, &c.id));
        let seen = placement_seen_by(&a.url, &index).await;
        for (shard, from, (status, body)) in [(0, a, one), (1, b, two)] {
            let wanted = if status == 200 { c } else { from };
            assert_eq!(
                seen[&shard],
                vec![wanted.id.clone()],
                "round {round}: moving shard {shard} answered {status} {body}"
            );
        }
        for node in [b, c] {
            let theirs = placement_seen_by(&node.url, &index).await;
            assert!(
                theirs.is_empty() || theirs == seen,
                "{}: {theirs:?}",
                node.id
            );
        }
    }
}

/// The node driving a move can stop halfway. The source finds out by asking,
/// and takes writes again; and the target, which has the files, has no index
/// that says it leads the shard.
#[tokio::test]
async fn a_move_nobody_is_driving_lets_writes_through_again() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("abandoned");
    let (status, body) = put(
        &a.url,
        &format!("/v1/indices/{index}"),
        schema(2, json!([a.id, a.id])),
    )
    .await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 10).await;

    let route = format!("/v1/indices/{index}/_schema");
    let token = "test-abandoned";
    // What `b` would send if it drove the move. It does not know this token,
    // as it would not after a restart.
    for op in [
        json!({"op": "hold", "token": token, "by": b.id, "version": 0}),
        json!({"op": "prepare", "shard": 1, "token": token}),
    ] {
        let (status, body) = post(&a.url, &route, op).await;
        assert_eq!(status, 200, "{body}");
        if body["files"].is_null() {
            continue;
        }
        let mut next = schema(2, json!([[a.id], [b.id]]));
        next["name"] = json!(index);
        next["placement_version"] = json!(1);
        let install = json!({
            "op": "install", "shard": 1, "token": token, "from": a.id,
            "manifest": body, "schema": next,
        });
        let (status, body) = post(&b.url, &route, install).await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(count_at(&b.url, &index).await.0, 404, "b leads nothing yet");

    let path = format!("/v1/indices/{index}/_doc?refresh=true");
    let write = || async {
        let late = json!({"id": "late", "body": "alpha"});
        post(&a.url, &path, late).await
    };
    assert_eq!(write().await.0, 409, "writes are held off during the copy");
    let deadline = Instant::now() + Duration::from_secs(20);
    while write().await.0 != 201 {
        assert!(Instant::now() < deadline, "writes are refused for good");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(total(&a.url, &index).await, 11);

    let (status, body) = relocate(&a.url, &index, 1, &a.id, &b.id).await;
    assert_eq!(status, 200, "and it can be moved: {body}");
    assert_eq!(total(&b.url, &index).await, 11);
}

/// A node that led a shard, gave it away and gets it back still has its own
/// old writes to it in its log. The copy that arrives has them already.
#[tokio::test]
async fn a_shard_that_comes_back_is_not_given_its_old_writes_again() {
    let nodes = cluster(&["a", "b", "c"]).await;
    let (a, b, c) = (&nodes[0], &nodes[1], &nodes[2]);
    let index = index_name("back");
    // `b` follows `a` on shard 0, which keeps the index and its log there while
    // the shards it leads are away, and says nothing of where that log ends.
    let mut wanted = schema(3, json!([[a.id, b.id], [b.id, c.id], [b.id, c.id]]));
    wanted["counters"] = json!([{"name": "likes", "type": "i64", "default": 0}]);
    let (status, body) = put(&a.url, &format!("/v1/indices/{index}"), wanted).await;
    assert_eq!(status, 201, "creating the index: {body}");

    let count = |id: usize, by: i64| {
        let (index, url) = (index.clone(), a.url.clone());
        async move {
            let ops = json!([{"kind": "incr", "name": "likes", "by": by}]);
            let (status, body) = post(
                &url,
                &format!("/v1/indices/{index}/_counters"),
                json!({"id": format!("d{id}"), "ops": ops}),
            )
            .await;
            assert!(status == 200 || status == 201, "counting: {body}");
        }
    };
    for id in 0..20 {
        for _ in 0..10 {
            count(id, 1).await;
        }
    }
    for (shard, from, to) in [(1, b, a), (2, b, a), (1, a, b)] {
        let (status, body) = relocate(&a.url, &index, shard, &from.id, &to.id).await;
        assert_eq!(status, 200, "moving to {}: {body}", to.id);
    }
    for id in 0..20 {
        count(id, 1).await;
    }
    for id in 0..20 {
        let path = format!("/v1/indices/{index}/_counters/d{id}");
        let (_, body) = get(&a.url, &path).await;
        assert_eq!(body["counters"]["likes"], json!(11), "d{id}: {body}");
    }
}

/// The source is told last, and may be down by then. Coming back, it must not
/// go on leading a shard that another node has.
#[tokio::test]
async fn a_node_that_missed_the_end_of_a_move_finds_out() {
    let nodes = cluster(&["a", "b"]).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let index = index_name("missed");
    let one = schema(1, json!([a.id]));
    let (status, body) = put(&a.url, &format!("/v1/indices/{index}"), one).await;
    assert_eq!(status, 201, "creating the index: {body}");
    fill(&a.url, &index, 10).await;

    let route = format!("/v1/indices/{index}/_schema");
    let token = "test-missed";
    let prepare = json!({"op": "prepare", "shard": 0, "token": token});
    let (status, manifest) = post(&a.url, &route, prepare).await;
    assert_eq!(status, 200, "{manifest}");
    let mut next = schema(1, json!([[b.id]]));
    next["name"] = json!(index);
    next["placement_version"] = json!(1);
    for op in [
        json!({
            "op": "install", "shard": 0, "token": token, "from": a.id,
            "manifest": manifest, "schema": next,
        }),
        json!({"op": "adopt", "version": 1, "nodes": [[b.id]], "create": next}),
    ] {
        let (status, body) = post(&b.url, &route, op).await;
        assert_eq!(status, 200, "{body}");
    }
    // A restart forgets that writes were refused, and here that is this.
    let (status, body) = post(&a.url, &route, json!({"op": "release", "token": token})).await;
    assert_eq!(status, 200, "{body}");

    let path = format!("/v1/indices/{index}/_doc?refresh=true");
    let late = json!({"id": "late", "body": "alpha"});
    let (status, body) = post(&a.url, &path, late.clone()).await;
    assert_ne!(status, 201, "written where nobody will find it: {body}");
    assert_eq!(count_at(&a.url, &index).await.0, 404);
    let (status, body) = post(&b.url, &path, late).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(total(&b.url, &index).await, 11);
}
