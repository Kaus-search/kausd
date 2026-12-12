//! Two nodes, one log: a leader's writes showing up on a follower.
//!
//! This is the claim Stage 2 makes, and the only test that checks it end to
//! end. Everything else verifies a part -- that a follower refuses writes,
//! that the Kafka source hands back what the broker gave it -- and none of
//! those would notice if the two halves never met.
//!
//! Skipped unless `KAUS_KAFKA_BROKERS` is set. CI sets it, pointing at a
//! Redpanda it starts.

use kaus_api::engine::Engine;
use kaus_api::{EngineOptions, Role, TantivyEngine};
use kaus_core::doc::Document;
use kaus_core::schema::{FieldDef, FieldType, IndexSchema};
use kaus_core::{DocId, Query, SearchRequest, Value, WriteOp};
use std::time::{Duration, Instant};

fn brokers() -> Option<Vec<String>> {
    let raw = std::env::var("KAUS_KAFKA_BROKERS").ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(raw.split(',').map(|s| s.trim().to_string()).collect())
}

/// A prefix per test, so two tests never share a topic.
fn prefix(tag: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("kaus-{tag}-{n}")
}

/// Create the single-partition topic the engine insists on.
fn create_topic(brokers: Vec<String>, name: &str) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let client = rskafka::client::ClientBuilder::new(brokers)
            .build()
            .await
            .unwrap();
        client
            .controller_client()
            .unwrap()
            .create_topic(name, 1, 1, 5_000)
            .await
            .unwrap();
    });
}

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

fn schema() -> IndexSchema {
    IndexSchema {
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id")],
        counters: Vec::new(),
        commit_interval_ms: 10,
    }
}

fn node(brokers: &[String], prefix: &str, role: Role) -> (TantivyEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        kafka_brokers: Some(brokers.to_vec()),
        kafka_topic_prefix: prefix.to_string(),
        role,
        ..Default::default()
    })
    .expect("open engine");
    engine.create_index(schema()).expect("create index");
    (engine, dir)
}

fn index(id: &str) -> WriteOp {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(id.to_string()));
    WriteOp::Index {
        doc: Document {
            id: DocId::from(id.to_string()),
            fields,
        },
        if_version: None,
    }
}

fn match_all() -> SearchRequest {
    SearchRequest {
        index: "t".into(),
        query: Query::MatchAll,
        from: 0,
        size: 50,
        sort: Vec::new(),
        collapse: None,
        aggs: Default::default(),
        source: Vec::new(),
        params: Default::default(),
        timeout_ms: None,
        track_total_hits: true,
        cursor: None,
    }
}

/// Wait for `engine` to report `want` hits, or fail saying what it had.
///
/// Replication is asynchronous by construction, so a test that reads once and
/// asserts would be testing the speed of a broker. It waits, with a bound: a
/// node that never catches up must fail rather than hang.
///
/// `commit_tick` stands in for the server's commit timer, which these tests
/// do not have: they build an engine directly, and a leader's writes are made
/// searchable by that timer rather than by the write path. A follower commits
/// its own batches, so it does not need this -- which is exactly why the
/// first version of these tests passed for the follower and hung for the
/// leader, and why the stand-in belongs here rather than in one test.
fn wait_for(engine: &TantivyEngine, want: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = usize::MAX;
    while Instant::now() < deadline {
        engine.commit_tick();
        last = engine.search(&match_all(), None).expect("search").total;
        if last == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{what}: wanted {want} documents, had {last} after 30s");
}

#[test]
fn a_follower_sees_what_the_leader_wrote() {
    let Some(brokers) = brokers() else {
        eprintln!("KAUS_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("repl");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (leader, _ld) = node(&brokers, &prefix, Role::Leader);
    let (follower, _fd) = node(&brokers, &prefix, Role::Follower);

    for i in 0..5 {
        leader
            .apply("t", index(&i.to_string()))
            .expect("leader writes");
    }

    // The leader has them once it commits. Search here is near-real-time, not
    // immediate, on a leader exactly as on a follower -- so this waits too,
    // rather than asserting and calling a commit cadence a replication bug.
    wait_for(&leader, 5, "the leader's own writes");

    // The follower gets them by reading the same log, having never spoken to
    // the leader.
    wait_for(&follower, 5, "after five writes");
}

#[test]
fn a_follower_that_starts_late_catches_up_from_the_beginning() {
    let Some(brokers) = brokers() else {
        eprintln!("KAUS_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("late");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (leader, _ld) = node(&brokers, &prefix, Role::Leader);
    for i in 0..3 {
        leader
            .apply("t", index(&i.to_string()))
            .expect("leader writes");
    }

    // Started after the writes happened, with no snapshot to restore from, so
    // its only route to the data is the log's history.
    let (follower, _fd) = node(&brokers, &prefix, Role::Follower);
    wait_for(&follower, 3, "catching up from an empty start");
}

#[test]
fn a_follower_keeps_up_with_writes_that_arrive_after_it_started() {
    let Some(brokers) = brokers() else {
        eprintln!("KAUS_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("live");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (leader, _ld) = node(&brokers, &prefix, Role::Leader);
    let (follower, _fd) = node(&brokers, &prefix, Role::Follower);

    leader.apply("t", index("first")).expect("write");
    wait_for(&follower, 1, "the first write");

    // The interesting half: the follower was already caught up and idle, and
    // has to notice a new record rather than only replay a backlog at boot.
    leader.apply("t", index("second")).expect("write");
    wait_for(&follower, 2, "a write after the follower was idle");
}

#[test]
fn a_follower_refuses_writes_even_with_a_real_log_behind_it() {
    let Some(brokers) = brokers() else {
        eprintln!("KAUS_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("refuse");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (follower, _fd) = node(&brokers, &prefix, Role::Follower);
    // It could physically produce to this topic. It must not, or there would
    // be two writers to one log and no ordering anybody agreed on.
    let err = follower.apply("t", index("x")).unwrap_err();
    assert!(format!("{err}").contains("follower"), "{err}");
}
