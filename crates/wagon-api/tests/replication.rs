//! Two nodes, one log: a leader's writes showing up on a follower.
//!
//! This is the claim Stage 2 makes, and the only test that checks it end to
//! end. Everything else verifies a part -- that a follower refuses writes,
//! that the Kafka source hands back what the broker gave it -- and none of
//! those would notice if the two halves never met.
//!
//! Skipped unless `WAGON_KAFKA_BROKERS` is set. CI sets it, pointing at a
//! Redpanda it starts.

use std::time::{Duration, Instant};
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, Role, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn brokers() -> Option<Vec<String>> {
    let raw = std::env::var("WAGON_KAFKA_BROKERS").ok()?;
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
    format!("wagon-{tag}-{n}")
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
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id")],
        counters: Vec::new(),
        commit_interval_ms: 10,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn named_node(
    brokers: &[String],
    prefix: &str,
    role: Role,
    node_id: &str,
) -> (TantivyEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        kafka_brokers: Some(brokers.to_vec()),
        kafka_topic_prefix: prefix.to_string(),
        node_id: node_id.to_string(),
        role,
        ..Default::default()
    })
    .expect("open engine");
    engine.create_index(schema()).expect("create index");
    (engine, dir)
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
        rerank: None,
        index: "t".into(),
        query: Query::MatchAll,
        from: 0,
        size: 50,
        sort: Vec::new(),
        collapse: None,
        aggs: Default::default(),
        source: Vec::new(),
        source_exclude: Vec::new(),
        params: Default::default(),
        timeout_ms: None,
        track_total_hits: true,
        routing: None,
        cursor: None,
        highlight: None,
        search_after: Vec::new(),
        post_filter: None,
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
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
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
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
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
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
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
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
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

// --- Handover ----------------------------------------------------------
//
// The rollout case. Every rolling update ends by restarting the leader, and
// for the length of that restart nothing accepts writes. Promoting a follower
// first shortens the gap to the length of one API call -- but only if the
// promotion is safe, which means the old leader's writes must stop counting
// even though nothing has told it anything.

#[test]
fn a_promoted_follower_accepts_writes() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("promote");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (leader, _ld) = named_node(&brokers, &prefix, Role::Leader, "a");
    let (follower, _fd) = named_node(&brokers, &prefix, Role::Follower, "b");

    leader.apply("t", index("before")).expect("leader writes");
    wait_for(&follower, 1, "the follower caught up");

    follower.apply("t", index("nope")).unwrap_err();
    follower.promote().expect("promote");
    follower
        .apply("t", index("after"))
        .expect("a promoted node accepts writes");

    wait_for(&follower, 2, "the new leader's own write");
}

#[test]
fn the_old_leader_stops_counting_without_being_told() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("fence");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (old, _od) = named_node(&brokers, &prefix, Role::Leader, "a");
    let (new, _nd) = named_node(&brokers, &prefix, Role::Follower, "b");

    old.apply("t", index("one")).expect("write");
    wait_for(&new, 1, "caught up before the handover");

    // The handover. Nothing reaches the old node: it is not stopped, not
    // demoted, not even aware. That is the situation this has to survive,
    // because an unreachable leader is the usual reason to promote at all.
    new.promote().expect("promote");
    new.apply("t", index("from-the-new-leader")).expect("write");
    wait_for(&new, 2, "the new leader's write");

    // The old leader still thinks it is in charge and writes again. It is
    // refused -- but by its own offset fence, not by the epoch: it never read
    // the new leader's record, so its writer sees a gap and will not apply
    // out of order. That is a second, independent thing standing in the way,
    // and worth knowing about: a stale leader cannot corrupt even its own
    // index.
    //
    // The record still reaches the log. `append` happens before `apply`, and
    // nothing can withdraw it once the broker has it. So the question the
    // epoch answers is the one that remains: what every *other* node does
    // with it.
    let err = old
        .apply("t", index("from-the-old-leader"))
        .expect_err("a stale leader should not be able to apply out of order");
    assert!(
        format!("{err}").contains("gap"),
        "expected the offset fence to refuse it: {err}"
    );

    // And the new leader discards it, having been told nothing by anyone.
    std::thread::sleep(Duration::from_secs(3));
    new.commit_tick();
    let total = new.search(&match_all(), None).expect("search").total;
    assert_eq!(
        total, 2,
        "a superseded leader's write was applied: the log has two writers"
    );
}

#[test]
fn a_demoted_leader_goes_back_to_following() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("demote");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (a, _ad) = named_node(&brokers, &prefix, Role::Leader, "a");
    let (b, _bd) = named_node(&brokers, &prefix, Role::Follower, "b");

    a.apply("t", index("one")).expect("write");
    wait_for(&b, 1, "b caught up");

    // The orderly version of a handover, which is what a rollout can do: the
    // outgoing leader steps down before the incoming one steps up.
    a.demote().expect("demote");
    a.apply("t", index("nope")).unwrap_err();
    b.promote().expect("promote");
    b.apply("t", index("two")).expect("write");

    // And the demoted node follows again, rather than sitting inert.
    wait_for(&a, 2, "a demoted leader picks the log back up");
}

#[test]
fn promotion_is_idempotent() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("idem");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (a, _ad) = named_node(&brokers, &prefix, Role::Leader, "a");
    a.apply("t", index("one")).expect("write");

    // An operator retrying a promotion it is not sure landed must not break
    // the node it is retrying against.
    a.promote().expect("promote");
    a.apply("t", index("two")).expect("write");
    a.promote().expect("promote again");
    a.apply("t", index("three")).expect("write");

    wait_for(&a, 3, "writes either side of two promotions");
}

#[test]
fn a_leader_keeps_its_writes_across_a_restart() {
    // The rollout path, and the realistic version of the epoch trap: the last
    // step of every rolling update restarts the leader. If it came back
    // unclaimed, it would replay its own higher-epoch events and then fence
    // everything it wrote afterwards -- 201 on every write, and none of them
    // there.
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("restart");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let dir = tempfile::tempdir().expect("tempdir");
    let opts = || EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        kafka_brokers: Some(brokers.clone()),
        kafka_topic_prefix: prefix.clone(),
        node_id: "node-a".into(),
        role: Role::Leader,
        ..Default::default()
    };

    {
        let leader = TantivyEngine::open(opts()).expect("open");
        leader.create_index(schema()).expect("create index");
        // An explicit promotion on top of the one at boot, because an operator
        // driving a handover will do exactly this.
        leader.promote().expect("promote");
        leader.apply("t", index("before")).expect("write");
        wait_for(&leader, 1, "before the restart");
    }

    let leader = TantivyEngine::open(opts()).expect("reopen");
    leader.apply("t", index("after")).expect("write");
    wait_for(&leader, 2, "after the restart");
}

#[test]
fn a_leader_claims_an_epoch_without_being_asked() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let prefix = prefix("claim");
    create_topic(brokers.clone(), &format!("{prefix}.t"));

    let (leader, _ld) = named_node(&brokers, &prefix, Role::Leader, "a");
    assert!(
        leader.leadership().epoch.is_claimed(),
        "a leader on a shared log must claim before it writes, or a restart \
         fences everything it wrote under the epoch it has forgotten"
    );

    // A follower claims nothing: it has taken no leadership.
    let (follower, _fd) = named_node(&brokers, &prefix, Role::Follower, "b");
    assert!(!follower.leadership().epoch.is_claimed());
}
