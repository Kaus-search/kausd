//! Where an index's shards live, when they do not all live here.
//!
//! An index can name a node per shard. A node opens the shards whose name is
//! its own and holds nothing else, so these tests are about the half of the
//! index that is somewhere else: that it is not opened, not counted, not
//! searched past, and above all not reported as absent when it is merely
//! elsewhere.
//!
//! These tests cover the single-node view: what one node does when asked
//! for something it cannot answer alone. Refusing is the point here -- a
//! partial answer returned as a whole one is the failure worth testing
//! against. Forwarding and scattering between nodes are built, and are
//! tested where they can be: `crates/wagon-server/tests/two_nodes.rs`,
//! which can start two of them.

use std::collections::BTreeMap;
use std::path::Path;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema, ShardNodes};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn keyword(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Keyword { lowercase: false },
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

fn text(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: true,
        },
        stored: true,
        indexed: true,
        fast: false,
        multi: false,
    }
}

/// Four shards, the first two here and the last two on `b`.
fn split_schema(me: &str, other: &str) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), keyword("tenant"), text("body")],
        counters: Vec::new(),
        commit_interval_ms: 10,
        shards: 4,
        routing_field: Some("tenant".into()),
        placement_version: 0,
        shard_nodes: Some(ShardNodes::Single(vec![
            me.into(),
            me.into(),
            other.into(),
            other.into(),
        ])),
    }
}

fn opts(dir: &Path, node_id: &str, peers: &[(&str, &str)]) -> EngineOptions {
    EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        node_id: node_id.to_string(),
        peers: peers
            .iter()
            .map(|(id, url)| ((*id).to_string(), (*url).to_string()))
            .collect::<BTreeMap<_, _>>(),
        ..Default::default()
    }
}

fn doc(i: usize) -> WriteOp {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(format!("d{i:04}")));
    fields.insert("tenant".to_string(), Value::Str(format!("t{}", i % 4)));
    fields.insert(
        "body".to_string(),
        Value::Str("alpha beta gamma".to_string()),
    );
    WriteOp::Index {
        doc: Document {
            id: DocId::from(format!("d{i:04}")),
            fields,
        },
        if_version: None,
    }
}

/// Which of four tenants land on the two shards this node holds.
fn mine_and_theirs(engine: &TantivyEngine) -> (Vec<String>, Vec<String>) {
    let schema = split_schema("a", "b");
    let mut mine = Vec::new();
    let mut theirs = Vec::new();
    for t in 0..4 {
        let tenant = format!("t{t}");
        if schema.shard_of(&tenant) < 2 {
            mine.push(tenant);
        } else {
            theirs.push(tenant);
        }
    }
    let _ = engine;
    (mine, theirs)
}

fn open_a(dir: &Path) -> TantivyEngine {
    let engine = TantivyEngine::open(opts(dir, "a", &[("b", "http://127.0.0.1:1")])).expect("open");
    engine.create_index(split_schema("a", "b")).expect("create");
    engine
}

#[test]
fn a_node_opens_only_the_shards_it_is_named_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = open_a(dir.path());

    // Shards 0 and 1 are this node's; 2 and 3 are not, so their directories
    // are never created. A node that opened all four would be holding -- and
    // writing to -- data another node owns.
    let base = dir.path().join("indices").join("t");
    assert!(base.join("shard-0").is_dir(), "shard 0 is this node's");
    assert!(base.join("shard-1").is_dir(), "shard 1 is this node's");
    assert!(
        !base.join("shard-2").exists(),
        "shard 2 belongs to node b and must not be opened here"
    );
    assert!(
        !base.join("shard-3").exists(),
        "shard 3 belongs to node b and must not be opened here"
    );
    drop(engine);
}

#[test]
fn writes_routed_here_work_and_writes_routed_away_say_where_they_went() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = open_a(dir.path());
    let (mine, theirs) = mine_and_theirs(&engine);
    assert!(
        !mine.is_empty() && !theirs.is_empty(),
        "the split should put some tenants on each node, or this proves nothing"
    );

    let results = engine.apply_batch("t", (0..40).map(doc).collect());
    let (ok, refused): (Vec<_>, Vec<_>) = results.iter().partition(|r| r.is_ok());
    assert!(!ok.is_empty(), "documents routed to this node should land");
    assert!(
        !refused.is_empty(),
        "documents routed to node b cannot be written here"
    );
    for r in &refused {
        let msg = r.as_ref().unwrap_err().to_string();
        assert!(
            msg.contains("node `b`"),
            "a refusal should name the node that holds the shard, got: {msg}"
        );
    }
}

#[test]
fn a_routed_search_for_a_local_tenant_answers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = open_a(dir.path());
    for r in engine.apply_batch("t", (0..40).map(doc).collect()) {
        // Half of these belong to node b; this test is about the other half.
        let _ = r;
    }
    engine.refresh("t").expect("refresh");

    let (mine, theirs) = mine_and_theirs(&engine);
    let mut req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 100})).expect("request");
    req.query = Query::MatchAll;

    req.routing = Some(mine[0].clone());
    let hits = engine
        .search(&req, None)
        .expect("a local tenant answers")
        .hits;
    assert!(!hits.is_empty(), "the tenant's documents are on this node");

    // And one that is not here says so rather than returning nothing.
    req.routing = Some(theirs[0].clone());
    let err = engine
        .search(&req, None)
        .expect_err("a tenant on node b cannot be answered here")
        .to_string();
    assert!(
        err.contains("node `b`"),
        "the refusal should name node b, got: {err}"
    );
}

#[test]
fn work_that_needs_every_shard_refuses_rather_than_answering_partly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = open_a(dir.path());
    for r in engine.apply_batch("t", (0..40).map(doc).collect()) {
        let _ = r;
    }
    engine.refresh("t").expect("refresh");

    // A search with no routing key would otherwise return this node's half of
    // the corpus and look like the whole of it.
    let mut req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 100})).expect("request");
    req.query = Query::MatchAll;
    let err = engine
        .search(&req, None)
        .expect_err("an unrouted search cannot be answered from half the shards")
        .to_string();
    assert!(
        err.contains("every shard"),
        "the refusal should say why, got: {err}"
    );

    assert!(
        engine.count("t", &Query::MatchAll).is_err(),
        "a count over half the shards is a wrong number, not a smaller one"
    );
    assert!(
        engine.index_info("t").is_err(),
        "an index's statistics are the index's, not this node's share"
    );
}

#[test]
fn a_document_on_another_node_is_not_reported_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = open_a(dir.path());

    // Routing is on `tenant`, so an id alone could name a document on any
    // shard -- including the two that are elsewhere. "Not found" would be the
    // same answer as for a document that never existed.
    let err = engine
        .doc_get("t", &DocId::from("d0001"))
        .expect_err("a get that cannot see every candidate shard must refuse")
        .to_string();
    assert!(
        err.contains("node `b`"),
        "the refusal should name the node that might hold it, got: {err}"
    );
}

#[test]
fn a_node_named_by_no_shard_refuses_to_open_the_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    // This node calls itself `c`, and the index knows only `a` and `b`.
    let engine = TantivyEngine::open(opts(
        dir.path(),
        "c",
        &[("a", "http://127.0.0.1:1"), ("b", "http://127.0.0.1:2")],
    ))
    .expect("open");
    let err = engine
        .create_index(split_schema("a", "b"))
        .expect_err("a node holding none of an index's shards should say so")
        .to_string();
    assert!(
        err.contains("holds none of them"),
        "the refusal should explain, got: {err}"
    );
}

#[test]
fn a_placement_naming_an_unconfigured_node_refuses_to_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Node `b` is named by the index but was never passed with --peer.
    let engine = TantivyEngine::open(opts(dir.path(), "a", &[])).expect("open");
    let err = engine
        .create_index(split_schema("a", "b"))
        .expect_err("a placement pointing at an unknown node should be caught at open")
        .to_string();
    assert!(
        err.contains("--peer b="),
        "the refusal should say how to fix it, got: {err}"
    );
}

#[test]
fn a_placement_that_does_not_cover_every_shard_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine =
        TantivyEngine::open(opts(dir.path(), "a", &[("b", "http://127.0.0.1:1")])).expect("open");
    let mut schema = split_schema("a", "b");
    schema.shard_nodes = Some(ShardNodes::Single(vec!["a".into(), "b".into()])); // two names, four shards
    let err = engine
        .create_index(schema)
        .expect_err("a placement must name one node per shard")
        .to_string();
    assert!(
        err.contains("must name every shard"),
        "the refusal should explain, got: {err}"
    );
}

#[test]
fn an_index_naming_no_nodes_is_wholly_this_nodes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), "a", &[])).expect("open");
    let mut schema = split_schema("a", "b");
    schema.shard_nodes = None;
    engine.create_index(schema).expect("create");

    // Everything works exactly as it did before placement existed: all four
    // shards are here, so nothing routes away and nothing refuses.
    for r in engine.apply_batch("t", (0..40).map(doc).collect()) {
        r.expect("every shard is local, so every write lands");
    }
    engine.refresh("t").expect("refresh");
    assert_eq!(
        engine.count("t", &Query::MatchAll).expect("count"),
        40,
        "an index that names no nodes counts all of itself"
    );
}
