//! A sharded index, against the same index unsharded.
//!
//! Sharding splits one logical index into N Tantivy indices and routes a
//! document to one of them by hashing its routing key. Almost everything that
//! can go wrong with that is invisible from the outside until it matters: a
//! document written to one shard and looked for on another, a delete that only
//! reached the shard that did not have it, a search that quietly answered from
//! a fraction of the corpus.
//!
//! So the shape of these tests is mostly differential. The same documents and
//! the same queries go to an unsharded index and to a sharded one, and the
//! answers have to match. A test that only checked the sharded index "looked
//! reasonable" would pass while returning a sixteenth of the data.

use std::collections::BTreeMap;
use std::path::Path;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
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

fn schema(shards: usize, routing_field: Option<&str>) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), keyword("tenant"), text("body")],
        counters: Vec::new(),
        commit_interval_ms: 10,
        shards,
        routing_field: routing_field.map(ToString::to_string),
        shard_nodes: None,
        placement_version: 0,
    }
}

fn opts(dir: &Path) -> EngineOptions {
    EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    }
}

const WORDS: &[&str] = &["alpha", "beta", "gamma", "delta", "common", "rare"];

fn doc(i: usize) -> WriteOp {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(format!("d{i:04}")));
    fields.insert("tenant".to_string(), Value::Str(format!("t{}", i % 4)));
    let body: String = (0..6)
        .map(|k| WORDS[(i + k) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ");
    fields.insert("body".to_string(), Value::Str(body));
    WriteOp::Index {
        doc: Document {
            id: DocId::from(format!("d{i:04}")),
            fields,
        },
        if_version: None,
    }
}

/// An engine with `n` documents loaded into an index of the given shape.
fn loaded(dir: &Path, shards: usize, routing_field: Option<&str>, n: usize) -> TantivyEngine {
    let engine = TantivyEngine::open(opts(dir)).expect("open");
    engine
        .create_index(schema(shards, routing_field))
        .expect("create");
    for r in engine.apply_batch("t", (0..n).map(doc).collect()) {
        r.expect("write");
    }
    engine.refresh("t").expect("refresh");
    engine
}

fn search(engine: &TantivyEngine, query: Query, routing: Option<&str>) -> Vec<String> {
    let mut req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 10_000})).expect("request");
    req.query = query;
    req.routing = routing.map(ToString::to_string);
    let mut ids: Vec<String> = engine
        .search(&req, None)
        .expect("search")
        .hits
        .into_iter()
        .map(|h| h.id.to_string())
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_sharded_index_returns_what_an_unsharded_one_returns() {
    let plain_dir = tempfile::tempdir().expect("tempdir");
    let plain = loaded(plain_dir.path(), 1, None, 400);

    for shards in [2usize, 4, 16] {
        let dir = tempfile::tempdir().expect("tempdir");
        let sharded = loaded(dir.path(), shards, None, 400);

        for query in [
            Query::MatchAll,
            Query::Term {
                field: "tenant".into(),
                value: Value::Str("t2".into()),
                case_insensitive: false,
            },
            Query::Match {
                field: "body".into(),
                text: "common".into(),
                operator: None,
                fuzziness: None,
                boost: None,
                minimum_should_match: None,
                options: Default::default(),
            },
        ] {
            assert_eq!(
                search(&sharded, query.clone(), None),
                search(&plain, query.clone(), None),
                "{shards} shards disagreed with one index on {query:?}"
            );
        }

        assert_eq!(
            sharded.index_info("t").expect("info").stats.num_docs,
            plain.index_info("t").expect("info").stats.num_docs,
            "{shards} shards reported a different document count"
        );
        assert_eq!(
            sharded.count("t", &Query::MatchAll).expect("count"),
            400,
            "{shards} shards counted wrongly"
        );
    }
}

#[test]
fn every_document_is_reachable_by_id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, None, 200);
    for i in 0..200 {
        let id = DocId::from(format!("d{i:04}"));
        assert!(
            engine.doc_get("t", &id).expect("get").is_some(),
            "{id} was written but cannot be found"
        );
    }
    // And one that was never written must not appear on any shard.
    assert!(engine
        .doc_get("t", &DocId::from("nope".to_string()))
        .expect("get")
        .is_none());
}

#[test]
fn multi_get_keeps_the_callers_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, None, 100);
    // Deliberately jumbled, and with a miss in the middle: the answers have to
    // line up with the ids asked for, which is the thing bucketing by shard
    // can quietly break.
    let ids: Vec<DocId> = ["d0005", "d0099", "missing", "d0000", "d0042"]
        .iter()
        .map(|s| DocId::from((*s).to_string()))
        .collect();
    let got = engine.doc_mget("t", &ids).expect("mget");
    let seen: Vec<Option<String>> = got
        .into_iter()
        .map(|o| o.map(|d| d.id.to_string()))
        .collect();
    assert_eq!(
        seen,
        vec![
            Some("d0005".to_string()),
            Some("d0099".to_string()),
            None,
            Some("d0000".to_string()),
            Some("d0042".to_string()),
        ]
    );
}

#[test]
fn a_delete_finds_the_shard_holding_the_document() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, None, 100);
    for i in (0..100).step_by(7) {
        let id = DocId::from(format!("d{i:04}"));
        engine
            .apply(
                "t",
                WriteOp::Delete {
                    id: id.clone(),
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("deleting {id} failed: {e}"));
    }
    engine.refresh("t").expect("refresh");
    let left = search(&engine, Query::MatchAll, None);
    assert_eq!(left.len(), 100 - (0..100).step_by(7).count());
    for i in (0..100).step_by(7) {
        assert!(!left.contains(&format!("d{i:04}")));
    }
}

#[test]
fn deleting_something_absent_is_still_not_found() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, None, 50);
    // Every shard says not-found; the engine must not turn that into success
    // just because it asked several.
    let err = engine
        .apply(
            "t",
            WriteOp::Delete {
                id: DocId::from("never-existed".to_string()),
                if_version: None,
            },
        )
        .expect_err("deleting a document that does not exist should fail");
    assert!(
        format!("{err}").contains("never-existed"),
        "unhelpful error: {err}"
    );
}

#[test]
fn routing_on_a_field_keeps_a_tenant_together() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, Some("tenant"), 400);

    // Routed to the one shard that can hold t2, this must return exactly the
    // documents an unrouted search over the whole index returns for t2.
    let q = Query::Term {
        field: "tenant".into(),
        value: Value::Str("t2".into()),
        case_insensitive: false,
    };
    let routed = search(&engine, q.clone(), Some("t2"));
    let scattered = search(&engine, q, None);
    assert_eq!(
        routed, scattered,
        "routing to t2's shard lost documents, so they are not all on one shard"
    );
    assert_eq!(routed.len(), 100, "expected a quarter of 400 documents");
}

#[test]
fn routing_on_a_field_rejects_a_document_without_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path())).expect("open");
    engine
        .create_index(schema(8, Some("tenant")))
        .expect("create");

    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str("x".into()));
    let err = engine
        .apply(
            "t",
            WriteOp::Index {
                doc: Document {
                    id: DocId::from("x".to_string()),
                    fields,
                },
                if_version: None,
            },
        )
        .expect_err("a document with no routing value has nowhere to go");
    assert!(
        format!("{err}").contains("tenant"),
        "the error should name the routing field: {err}"
    );
}

/// What cannot be merged correctly must say so rather than answer.
///
/// Aggregations used to be on this list and are not any more: a shard now
/// hands back its uncut fruits and the fan-out merges those, which is exact.
/// See `tests/sharded_aggs.rs`, which checks that against the one-shard
/// answer. What is left here genuinely cannot be merged from finished
/// per-shard results.
#[test]
fn what_needs_one_shard_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 4, None, 100);

    // An aggregation over every shard answers, and counts the whole index.
    let mut req: SearchRequest = serde_json::from_value(serde_json::json!({
        "index": "t",
        "size": 10,
        "aggs": {"by_tenant": {"type": "terms", "field": "tenant"}}
    }))
    .expect("request");
    let across = engine
        .search(&req, None)
        .expect("aggregations now merge across shards");
    assert!(
        !across.aggs.is_empty(),
        "the fan-out returned no aggregations"
    );

    // Routed, it sees one shard, so it must count fewer documents than the
    // fan-out did. Without this the test would pass on an engine that
    // quietly answered from shard zero alone.
    req.routing = Some("t2".to_string());
    let routed = engine
        .search(&req, None)
        .expect("a routed search is a single-index search");
    let sum = |v: &serde_json::Value| -> u64 {
        v.get("buckets")
            .and_then(|b| b.as_array())
            .map(|b| {
                b.iter()
                    .filter_map(|x| x.get("doc_count").and_then(serde_json::Value::as_u64))
                    .sum()
            })
            .unwrap_or(0)
    };
    let whole = sum(&across.aggs["by_tenant"]);
    let one = sum(&routed.aggs["by_tenant"]);
    assert!(
        whole > one && one > 0,
        "the fan-out should cover more documents than one shard: {whole} vs {one}"
    );

    // A cursor still needs one shard: each shard's cursor marks a place in
    // its own ordering, and there is no merging those.
    let cursored: SearchRequest = serde_json::from_value(serde_json::json!({
        "index": "t",
        "size": 10,
        "cursor": "whatever"
    }))
    .expect("request");
    let msg = format!(
        "{}",
        engine
            .search(&cursored, None)
            .expect_err("a cursor cannot be merged across shards")
    );
    assert!(
        msg.contains("routing"),
        "the error should say what to do: {msg}"
    );
}

/// A scroll walks one shard, and it has to be the right one.
///
/// The failure this guards against is quiet: looking the index up by name
/// again on the second page lands on shard zero, and the walk carries on
/// through another shard's documents without erroring. So this checks which
/// documents came back, not that the calls succeeded.
#[test]
fn a_routed_scroll_walks_its_own_shard() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, Some("tenant"), 400);

    let mut req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 7})).expect("request");
    req.routing = Some("t2".into());

    let (first, id) = engine
        .scroll_start(&req, 60_000, None)
        .expect("a routed scroll has one shard to pin");
    let total = first.total;
    let mut seen: Vec<String> = first.hits.iter().map(|h| h.id.to_string()).collect();
    loop {
        // The id does not change between pages; the second element is the
        // index the scroll is walking, which is what the HTTP layer echoes.
        let (page, _index) = engine.scroll_next(&id, 60_000, None).expect("next page");
        if page.hits.is_empty() {
            break;
        }
        seen.extend(page.hits.iter().map(|h| h.id.to_string()));
        assert!(seen.len() <= 400, "the scroll did not terminate");
    }

    // Documents are spread over four tenants, so a quarter belong to t2.
    let expected = search(&engine, Query::MatchAll, Some("t2"));
    assert_eq!(
        total,
        expected.len(),
        "the total is the shard's, not the index's"
    );
    seen.sort();
    seen.dedup();
    assert_eq!(seen, expected, "the walk returned exactly its own shard");
}

/// Without a routing key there is no single shard to pin, and a cursor from
/// merged results would describe a position in no index at all.
#[test]
fn an_unrouted_scroll_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, Some("tenant"), 80);

    let req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 10})).expect("request");
    let err = engine
        .scroll_start(&req, 60_000, None)
        .expect_err("a scroll across eight shards cannot be answered");
    let msg = err.to_string();
    assert!(
        msg.contains("scroll") && msg.contains("shard"),
        "the error should say what could not be done: {msg}"
    );
}

/// Explain has to find the shard the document is on, which its id does not
/// say when documents are routed by another field.
#[test]
fn explain_finds_a_document_on_any_shard() {
    use wagon_api::engine::ExplainRequest;

    let dir = tempfile::tempdir().expect("tempdir");
    let engine = loaded(dir.path(), 8, Some("tenant"), 400);

    // Consecutive ids go to different tenants and so to different shards.
    for id in ["d0000", "d0137", "d0399"] {
        let req = ExplainRequest {
            id: DocId::from(id),
            query: Query::MatchAll,
            params: Default::default(),
        };
        let resp = engine
            .explain("t", &req)
            .unwrap_or_else(|e| panic!("explain for {id} should find its shard: {e}"));
        assert!(resp.matched, "{id} should match match_all");
    }

    let missing = ExplainRequest {
        id: DocId::from("nope"),
        query: Query::MatchAll,
        params: Default::default(),
    };
    assert!(
        engine.explain("t", &missing).is_err(),
        "a document on no shard is not found"
    );
}

/// Every shard recovers from the one log they share.
///
/// The shards of an index append to a single write-ahead log, so a record in
/// it names one shard and is nothing to the other fifteen. On restart each
/// shard reads the whole log and has to take only its own records from it. If
/// it took another shard's, documents would land on a shard no routed query
/// will look at; if it refused to skip them, it would stop at the first one.
#[test]
fn every_shard_recovers_from_the_shared_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let before = {
        let engine = loaded(dir.path(), 8, Some("tenant"), 300);
        let ids = search(&engine, Query::MatchAll, None);
        assert_eq!(ids.len(), 300, "all 300 should be there before the restart");
        // No explicit shutdown and no snapshot: recovery is from the log.
        ids
    };

    let engine = TantivyEngine::open(opts(dir.path())).expect("reopen");
    engine.refresh("t").expect("refresh");
    assert_eq!(
        search(&engine, Query::MatchAll, None),
        before,
        "every document should come back, on the shard that held it"
    );

    // Routing still finds each tenant where it was, which is what would break
    // if a record had been replayed onto the wrong shard.
    for tenant in ["t0", "t1", "t2", "t3"] {
        let routed = search(&engine, Query::MatchAll, Some(tenant));
        assert!(
            !routed.is_empty(),
            "tenant {tenant} should still be reachable by routing"
        );
        for id in &routed {
            let n: usize = id[1..].parse().expect("id");
            assert_eq!(
                format!("t{}", n % 4),
                tenant,
                "{id} came back on the shard for {tenant}, which is not its own"
            );
        }
    }
}

/// Writing carries on after a restart.
///
/// Each shard's writer fences on the shared log's offsets, so a restart has to
/// leave all of them agreeing on where the log has got to. If one came back
/// behind, the next write routed to it would be refused as a gap.
#[test]
fn a_recovered_sharded_index_still_takes_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    drop(loaded(dir.path(), 8, Some("tenant"), 120));

    let engine = TantivyEngine::open(opts(dir.path())).expect("reopen");
    // Enough of them to reach every shard, so no shard's fence goes untested.
    for r in engine.apply_batch("t", (120..240).map(doc).collect()) {
        r.expect("a write after recovery should be accepted");
    }
    engine.refresh("t").expect("refresh");
    assert_eq!(
        search(&engine, Query::MatchAll, None).len(),
        240,
        "the documents written before and after the restart should all be there"
    );
}

// ------------------------------------------------- scores across shards ---

/// Write `n` documents of identical text, skewing them hard across shards.
///
/// The routing key is chosen so that one shard holds almost all of them and
/// another holds one. If each shard scores against its own statistics, the
/// lone document's term looks rare and it outranks the rest; if they score
/// against the index's, every document scores the same because every
/// document says the same thing.
fn skewed(dir: &Path, shards: usize) -> TantivyEngine {
    let engine = TantivyEngine::open(opts(dir)).expect("open");
    engine
        .create_index(schema(shards, Some("tenant")))
        .expect("create");

    // Find two routing keys that land on different shards.
    let sch = schema(shards, Some("tenant"));
    let mut by_shard: BTreeMap<usize, String> = BTreeMap::new();
    for i in 0..200 {
        let key = format!("t{i}");
        by_shard.entry(sch.shard_of(&key)).or_insert(key);
    }
    if shards > 1 {
        assert!(
            by_shard.len() >= 2,
            "needs keys on at least two shards, got {by_shard:?}"
        );
    }
    let mut keys = by_shard.into_values();
    let crowded = keys.next().unwrap();
    // With one shard everything lands together, which is the point of the
    // comparison: the unsharded scores are what the sharded ones must match.
    let lonely = keys.next().unwrap_or_else(|| crowded.clone());

    let mut ops = Vec::new();
    for i in 0..9usize {
        let tenant = if i == 0 { &lonely } else { &crowded };
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str(format!("d{i}")));
        fields.insert("tenant".to_string(), Value::Str(tenant.clone()));
        fields.insert("body".to_string(), Value::Str("rare rare rare".to_string()));
        ops.push(WriteOp::Index {
            doc: Document {
                id: DocId::from(format!("d{i}")),
                fields,
            },
            if_version: None,
        });
    }
    for r in engine.apply_batch("t", ops) {
        r.expect("write");
    }
    engine.refresh("t").expect("refresh");
    engine
}

fn scores(engine: &TantivyEngine) -> Vec<f32> {
    let mut req: SearchRequest =
        serde_json::from_value(serde_json::json!({"index": "t", "size": 100})).expect("request");
    req.query = Query::Match {
        field: "body".into(),
        text: "rare".into(),
        operator: Default::default(),
        fuzziness: None,
        boost: None,
        minimum_should_match: None,
        options: Default::default(),
    };
    engine
        .search(&req, None)
        .expect("search")
        .hits
        .into_iter()
        .map(|h| h.score)
        .collect()
}

#[test]
fn every_shard_scores_against_the_whole_index() {
    // The claim the sharded search makes: hits from different shards are
    // merged by score, which is only meaningful if the scores were computed
    // against the same statistics. Nine documents with identical text must
    // score identically however they are spread.
    let dir = tempfile::tempdir().unwrap();
    let got = scores(&skewed(dir.path(), 4));
    assert_eq!(got.len(), 9, "every document should match");

    let spread =
        got.iter().cloned().fold(f32::MIN, f32::max) - got.iter().cloned().fold(f32::MAX, f32::min);
    assert!(
        spread < 1e-5,
        "identical documents scored differently depending on their shard: {got:?}. \
         Each shard scored against its own statistics, so merging by score ranks \
         by where a document landed rather than by what it says."
    );
}

#[test]
fn a_sharded_index_scores_like_an_unsharded_one() {
    // And the scores are not merely equal to each other but equal to what
    // one index would have produced: a cluster that agreed on the wrong
    // number would pass the test above.
    let one = tempfile::tempdir().unwrap();
    let many = tempfile::tempdir().unwrap();
    let unsharded = scores(&skewed(one.path(), 1));
    let sharded = scores(&skewed(many.path(), 4));
    assert_eq!(unsharded.len(), sharded.len());
    for (a, b) in unsharded.iter().zip(&sharded) {
        assert!(
            (a - b).abs() < 1e-5,
            "sharded scored {sharded:?} where unsharded scored {unsharded:?}"
        );
    }
}
