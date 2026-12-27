//! A shard keeps what it holds when its leader changes.
//!
//! What a copy holds is in its index and its stores and in no log of its own,
//! so none of the ways a leader recovers apply to it: replaying its own log
//! finds nothing there, or what an earlier leadership wrote.

mod common;

use common::crash;
use serde_json::json;
use std::path::Path;
use wagon_api::engine::Engine;
use wagon_api::tantivy_engine::ObjectReplication;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::schema::{IndexSchema, ShardNodes};
use wagon_core::{SearchRequest, WriteOp};
use wagon_snapshot::repository::Repositories;

const STREAM: &str = "wal";

fn options(dir: &Path, me: &str) -> EngineOptions {
    let peers = ["a", "b"].into_iter().filter(|n| *n != me);
    EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        wal_segment_bytes: 500,
        node_id: me.into(),
        peers: peers.map(|n| (n.into(), "http://unused".into())).collect(),
        ..Default::default()
    }
}

fn open(dir: &Path, me: &str) -> TantivyEngine {
    TantivyEngine::open(options(dir, me)).expect("open")
}

fn placed(leaders: [[&str; 2]; 2]) -> ShardNodes {
    serde_json::from_value(json!(leaders)).expect("placement")
}

/// `a` leads the first shard, `b` the second, and each has a copy of the
/// other's.
fn schema() -> IndexSchema {
    let field = |name: &str, ftype: &str| json!({"name": name, "type": ftype, "stored": true, "indexed": true, "fast": true});
    serde_json::from_value(json!({
        "name": "t", "id_field": "id", "commit_interval_ms": 10, "shards": 2,
        "shard_nodes": [["a", "b"], ["b", "a"]],
        "fields": [field("id", "keyword"), field("n", "i64")],
        "counters": [{"name": "likes", "type": "i64", "default": 0}],
    }))
    .expect("schema")
}

/// An id that starts with `name` and belongs to `shard`.
fn id(shard: usize, name: &str) -> String {
    let schema = schema();
    (0..)
        .map(|i| format!("{name}-{i}"))
        .find(|id| schema.shard_of(id) == shard)
        .unwrap()
}

fn write(engine: &TantivyEngine, op: serde_json::Value) {
    let op: WriteOp = serde_json::from_value(op).expect("op");
    engine.apply("t", op).expect("write");
}

fn put(engine: &TantivyEngine, shard: usize, name: &str, n: i64) {
    let doc = json!({"id": id(shard, name), "n": n});
    write(engine, json!({"op": "index", "doc": doc}));
}

fn like(engine: &TantivyEngine, shard: usize, name: &str) {
    let ops = json!([{"kind": "incr", "name": "likes", "by": 1}]);
    let id = id(shard, name);
    write(engine, json!({"op": "counters", "id": id, "ops": ops}));
}

/// What the server does after every write: ask the copy where it is, and send
/// it the log from there.
fn ship(from: &TantivyEngine, name: &str, to: &TantivyEngine) {
    let mut next = to
        .apply_replicated("t", name, STREAM, &[], None, false)
        .unwrap();
    loop {
        let events = from.log_batch("t", STREAM, next, 100).unwrap();
        if events.is_empty() {
            return;
        }
        next = to
            .apply_replicated("t", name, STREAM, &events, None, true)
            .unwrap();
    }
}

fn take_over(engine: &TantivyEngine) {
    let done = engine.take_over_shards("t", None).expect("take over");
    assert_eq!(done.promoted.len(), 1);
}

/// Name, `n`, version and likes of everything in `shard`, as `engine` sees it.
fn holds(engine: &TantivyEngine, shard: usize) -> Vec<(String, i64, u64, i64)> {
    engine.refresh("t").unwrap();
    let request: SearchRequest = serde_json::from_value(json!({
        "index": "t", "size": 1000, "routing": id(shard, "any"),
        "query": {"type": "match_all"},
    }))
    .unwrap();
    let hits = engine.search(&request, None).expect("search").hits;
    let mut all: Vec<_> = hits
        .into_iter()
        .map(|hit| {
            let doc = engine.doc_get("t", &hit.id).unwrap();
            let doc = doc.expect("a document that is found can be read");
            let likes = engine.counters_get("t", &hit.id).unwrap();
            let likes = serde_json::to_value(likes).unwrap()["counters"]["likes"].as_i64();
            let name = hit.id.rsplit_once('-').unwrap().0.to_string();
            let n = doc.source["n"].as_i64().unwrap();
            (name, n, doc.version, likes.unwrap())
        })
        .collect();
    all.sort();
    all
}

type Node = (TantivyEngine, tempfile::TempDir);

/// Nodes `a` and `b`, each with the directory it keeps its data in.
fn pair() -> (Node, Node) {
    let node = |me: &str| {
        let dir = tempfile::tempdir().unwrap();
        let engine = open(dir.path(), me);
        engine.create_index(schema()).unwrap();
        (engine, dir)
    };
    (node("a"), node("b"))
}

#[test]
fn a_copy_that_takes_over_has_everything_it_was_sent() {
    let ((a, _a_dir), (b, b_dir)) = pair();
    // Enough of b's own that its log no longer starts at its beginning.
    for i in 0..30 {
        put(&b, 1, &format!("own{i}"), i);
    }
    b.snapshot().unwrap();
    for id in ["x", "y"] {
        put(&a, 0, id, 1);
    }
    put(&a, 0, "x", 2);
    like(&a, 0, "x");
    ship(&a, "a", &b);

    take_over(&b);
    let expected = [("x".into(), 2, 2, 1), ("y".into(), 1, 1, 0)];
    assert_eq!(holds(&b, 0), expected);
    assert_eq!(holds(&b, 1).len(), 30);

    // And goes on from there, through a crash.
    put(&b, 0, "y", 5);
    like(&b, 0, "x");
    let expected = [("x".into(), 2, 2, 2), ("y".into(), 5, 2, 0)];
    assert_eq!(holds(&b, 0), expected);
    let left = crash(b_dir.path());
    let b = open(left.path(), "b");
    assert_eq!(holds(&b, 0), expected);
    assert_eq!(holds(&b, 1).len(), 30);
}

/// Opening an index again opens all of it, and what a copy was sent since its
/// last snapshot is in no log on this node.
#[test]
fn the_other_copies_keep_what_they_were_sent_when_one_changes() {
    let led_by_a = IndexSchema {
        shard_nodes: Some(placed([["a", "b"], ["a", "b"]])),
        ..schema()
    };
    let node = |me: &str| {
        let dir = tempfile::tempdir().unwrap();
        let engine = open(dir.path(), me);
        engine.create_index(led_by_a.clone()).unwrap();
        (engine, dir)
    };
    let ((a, _a), (b, _b)) = (node("a"), node("b"));
    let write_and_ship = |name: &str| {
        for shard in [0, 1] {
            put(&a, shard, name, 1);
            like(&a, shard, name);
        }
        ship(&a, "a", &b);
        assert_eq!(holds(&b, 1), holds(&a, 1));
    };

    write_and_ship("first");
    let copy = a.stage_copy("t", 0, "token").unwrap();
    b.install_copy("t", 0, "a", copy.lineage.as_ref(), &copy.dir)
        .unwrap();
    assert_eq!(holds(&b, 0), holds(&a, 0), "the shard that was replaced");
    assert_eq!(holds(&b, 1), holds(&a, 1), "the one that was not");

    write_and_ship("second");
    b.take_over_shards("t", Some(0)).unwrap();
    assert_eq!(holds(&b, 0), holds(&a, 0), "the shard that was taken over");
    assert_eq!(holds(&b, 1), holds(&a, 1), "the one that was not");
}

#[test]
fn leading_again_does_not_bring_back_what_was_written_the_first_time() {
    let ((a, a_dir), (b, _b_dir)) = pair();
    put(&a, 0, "x", 1);
    like(&a, 0, "x");
    ship(&a, "a", &b);
    take_over(&b);
    a.adopt_placement("t", b.schema_of("t").unwrap()).unwrap();
    put(&b, 0, "x", 2);
    ship(&b, "b", &a);
    assert_eq!(holds(&a, 0), [("x".into(), 2, 2, 1)]);

    // a's log still has the first write and the like.
    a.take_over_shards("t", Some(0)).unwrap();
    assert_eq!(holds(&a, 0), [("x".into(), 2, 2, 1)]);
    let left = crash(a_dir.path());
    assert_eq!(holds(&open(left.path(), "a"), 0), [("x".into(), 2, 2, 1)]);
}

/// A copy that restarts before its first snapshot has its index and an empty
/// document store.
#[test]
fn a_restarted_copy_takes_over_without_doubling_its_documents() {
    let ((a, _a_dir), (b, b_dir)) = pair();
    put(&a, 0, "x", 1);
    put(&a, 0, "x", 2);
    ship(&a, "a", &b);
    let left = crash(b_dir.path());
    let b = open(left.path(), "b");
    take_over(&b);
    assert_eq!(holds(&b, 0), [("x".into(), 2, 2, 0)]);
    put(&b, 0, "x", 3);
    assert_eq!(holds(&b, 0), [("x".into(), 3, 3, 0)]);
}

#[test]
fn a_placement_changed_while_the_node_was_down_loses_nothing() {
    for snapshot in [false, true] {
        let ((a, _a_dir), (b, b_dir)) = pair();
        put(&b, 1, "own", 1);
        put(&a, 0, "x", 1);
        ship(&a, "a", &b);
        if snapshot {
            b.snapshot().unwrap();
        }
        let left = crash(b_dir.path());
        let path = left.path().join("schemas/t.json");
        let mut edited: IndexSchema =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edited.shard_nodes = Some(placed([["b", "a"], ["b", "a"]]));
        std::fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();

        let b = open(left.path(), "b");
        assert_eq!(holds(&b, 0), [("x".into(), 1, 1, 0)]);
        put(&b, 0, "x", 2);
        let again = crash(left.path());
        let b = open(again.path(), "b");
        assert_eq!(holds(&b, 0), [("x".into(), 2, 2, 0)]);
        assert_eq!(holds(&b, 1), [("own".into(), 1, 1, 0)]);
    }
}

#[test]
fn a_leader_that_steps_down_keeps_what_it_wrote() {
    let ((a, a_dir), (b, _b_dir)) = pair();
    put(&a, 0, "x", 1);
    like(&a, 0, "x");
    ship(&a, "a", &b);
    take_over(&b);
    a.adopt_placement("t", b.schema_of("t").unwrap()).unwrap();
    assert_eq!(holds(&a, 0), [("x".into(), 1, 1, 1)]);
    // Nothing in its log is replayed for a shard it no longer leads.
    let left = crash(a_dir.path());
    assert_eq!(holds(&open(left.path(), "a"), 0), [("x".into(), 1, 1, 1)]);
}

/// Followers of a bucket take the highest offset in it for the newest
/// contents, whichever node's offset it is.
/// A node that replicates through `bucket`, holding `schema`.
fn bucket_node(bucket: &Path, me: &str, schema: IndexSchema) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let mut repos = Repositories::load(dir.path()).unwrap();
    let repo = json!({
        "name": "shared", "type": "fs", "settings": {"location": bucket}
    });
    let repo = serde_json::from_value(repo).unwrap();
    repos.repositories.insert("shared".into(), repo);
    repos.save(dir.path()).unwrap();
    let engine = TantivyEngine::open(EngineOptions {
        object_replication: Some(ObjectReplication {
            repo: "shared".into(),
            publish_every: std::time::Duration::from_secs(3600),
            poll_every: std::time::Duration::from_secs(3600),
        }),
        ..options(dir.path(), me)
    })
    .unwrap();
    engine.create_index(schema).unwrap();
    (engine, dir)
}

#[test]
fn a_new_leader_publishes_generations_newer_than_the_last_ones() {
    let bucket = tempfile::tempdir().unwrap();
    let start = |me: &str| bucket_node(bucket.path(), me, schema());
    let ((a, a_dir), (b, b_dir)) = (start("a"), start("b"));
    for i in 0..20 {
        put(&a, 0, &format!("{i:02}"), i);
    }
    a.publish_generations().unwrap();

    // b has not fetched that yet, and its own log is empty.
    take_over(&b);
    assert_eq!(holds(&b, 0).len(), 20);
    put(&b, 0, "20", 20);
    b.publish_generations().unwrap();
    let left = crash(b_dir.path());
    assert_eq!(holds(&open(left.path(), "b"), 0).len(), 21);

    a.adopt_placement("t", b.schema_of("t").unwrap()).unwrap();
    let moved = a.fetch_generations().unwrap();
    assert_eq!(moved, ["t"]);
    drop(a);
    let a = open(a_dir.path(), "a");
    assert_eq!(holds(&a, 0).len(), 21);
}

/// A generation written under fields the reader has not heard of used to close
/// the index on that node, and it stayed closed.
#[test]
fn fields_added_by_the_leader_come_with_the_generation() {
    let bucket = tempfile::tempdir().unwrap();
    let one = IndexSchema {
        shards: 1,
        shard_nodes: Some(serde_json::from_value(json!([["a", "b"]])).unwrap()),
        ..schema()
    };
    let start = |me: &str| bucket_node(bucket.path(), me, one.clone());
    let ((a, _a), (b, _b)) = (start("a"), start("b"));
    let field =
        json!({"name": "colour", "type": "keyword", "stored": true, "indexed": true, "fast": true});
    let field = serde_json::from_value(field).unwrap();
    a.add_fields("t", vec![field]).unwrap();
    write(
        &a,
        json!({"op": "index", "doc": {"id": "x", "colour": "red"}}),
    );
    a.publish_generations().unwrap();

    b.take_over_shards("t", None).unwrap();
    assert_eq!(
        b.schema_of("t").unwrap().fields,
        a.schema_of("t").unwrap().fields
    );
    let doc = b.doc_get("t", &"x".to_string()).unwrap().unwrap();
    assert_eq!(doc.source["colour"], "red");
}
