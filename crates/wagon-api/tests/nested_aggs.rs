//! `terms` with sub-aggregations, through the engine rather than the
//! collector alone.
//!
//! Every seam between a request and a bucket is somewhere a sub-aggregation
//! can be dropped without anything failing: the plan compiles, the segments
//! collect, the merge runs, and the answer comes back with the buckets right
//! and the children missing. That is the failure this file exists for -- the
//! same one the synonym work hit, where a unit suite passed while the running
//! engine did not.

use serde_json::Value as Json;
use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::search::Aggregation;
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

fn float(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::F64,
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

struct Fixture {
    engine: TantivyEngine,
    _dir: tempfile::TempDir,
}

/// Six sales across three regions and four reps, so a count, a sum and a
/// second level of grouping all have something to disagree about.
fn corpus() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            streaming: None,
            name: "sales".into(),
            id_field: "id".into(),
            fields: vec![
                keyword("id"),
                keyword("region"),
                keyword("rep"),
                float("amount"),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");

    let f = Fixture { engine, _dir: dir };
    for (id, region, rep, amount) in [
        ("1", "north", "ada", 100.0),
        ("2", "north", "ada", 300.0),
        ("3", "north", "bob", 200.0),
        ("4", "south", "cy", 50.0),
        ("5", "south", "cy", 70.0),
        ("6", "east", "dee", 1000.0),
    ] {
        f.write(id, region, rep, amount);
    }
    f
}

impl Fixture {
    fn write(&self, id: &str, region: &str, rep: &str, amount: f64) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("region".into(), Value::Str(region.into()));
        fields.insert("rep".into(), Value::Str(rep.into()));
        fields.insert("amount".into(), Value::F64(amount));
        self.engine
            .apply(
                "sales",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
        self.engine.refresh("sales").expect("refresh");
    }

    fn aggregate(&self, aggs: BTreeMap<String, Aggregation>) -> BTreeMap<String, Json> {
        self.try_aggregate(aggs)
            .unwrap_or_else(|e| panic!("search: {e}"))
    }

    fn try_aggregate(
        &self,
        aggs: BTreeMap<String, Aggregation>,
    ) -> wagon_core::Result<BTreeMap<String, Json>> {
        let req = SearchRequest {
            rerank: None,
            index: "sales".into(),
            query: Query::MatchAll,
            from: 0,
            size: 0,
            sort: Vec::new(),
            collapse: None,
            aggs,
            source: Vec::new(),
            source_exclude: Vec::new(),
            params: Default::default(),
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            highlight: None,
            search_after: Vec::new(),
            post_filter: None,
        };
        Ok(self.engine.search(&req, None)?.aggs)
    }
}

fn one(name: &str, agg: Aggregation) -> BTreeMap<String, Aggregation> {
    let mut m = BTreeMap::new();
    m.insert(name.to_string(), agg);
    m
}

fn buckets(aggs: &BTreeMap<String, Json>, name: &str) -> Vec<Json> {
    aggs.get(name)
        .and_then(|a| a.get("buckets"))
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("aggregation `{name}` has no buckets: {aggs:?}"))
        .clone()
}

#[test]
fn a_statistic_is_computed_inside_each_bucket() {
    let f = corpus();
    let got = f.aggregate(one(
        "by_region",
        Aggregation::Terms {
            field: "region".into(),
            size: 10,
            aggs: one(
                "revenue",
                Aggregation::Stats {
                    field: "amount".into(),
                },
            ),
        },
    ));
    let got = buckets(&got, "by_region");
    assert_eq!(got.len(), 3, "three regions: {got:?}");

    // North holds the most documents, so it sorts first.
    assert_eq!(got[0]["key"], "north");
    assert_eq!(got[0]["doc_count"], 3);
    assert_eq!(
        got[0]["revenue"]["sum"], 600.0,
        "the statistic is over the bucket's documents, not the index's: {:?}",
        got[0]
    );
    assert_eq!(got[0]["revenue"]["max"], 300.0);

    let east = got.iter().find(|b| b["key"] == "east").expect("east");
    assert_eq!(east["doc_count"], 1);
    assert_eq!(
        east["revenue"]["sum"], 1000.0,
        "one big sale must not leak into another region's statistics"
    );
}

#[test]
fn buckets_nest_inside_buckets() {
    let f = corpus();
    let got = f.aggregate(one(
        "by_region",
        Aggregation::Terms {
            field: "region".into(),
            size: 10,
            aggs: one(
                "by_rep",
                Aggregation::Terms {
                    field: "rep".into(),
                    size: 10,
                    aggs: one(
                        "revenue",
                        Aggregation::Stats {
                            field: "amount".into(),
                        },
                    ),
                },
            ),
        },
    ));
    let regions = buckets(&got, "by_region");
    let north = regions.iter().find(|b| b["key"] == "north").expect("north");
    let reps = north["by_rep"]["buckets"].as_array().expect("reps");

    // Two levels of grouping and a statistic at the bottom, from one request.
    assert_eq!(reps.len(), 2, "ada and bob: {reps:?}");
    assert_eq!(reps[0]["key"], "ada");
    assert_eq!(reps[0]["doc_count"], 2);
    assert_eq!(reps[0]["revenue"]["sum"], 400.0);
    assert_eq!(reps[1]["key"], "bob");
    assert_eq!(reps[1]["revenue"]["sum"], 200.0);

    // A rep of one region does not appear under another.
    let south = regions.iter().find(|b| b["key"] == "south").expect("south");
    let south_reps = south["by_rep"]["buckets"].as_array().expect("reps");
    assert_eq!(south_reps.len(), 1);
    assert_eq!(south_reps[0]["key"], "cy");
}

#[test]
fn the_plain_form_still_answers_the_way_it_did() {
    // The fast path is a different branch now. It must not have moved.
    let f = corpus();
    let got = f.aggregate(one(
        "r",
        Aggregation::Terms {
            field: "region".into(),
            size: 10,
            aggs: BTreeMap::new(),
        },
    ));
    let got = buckets(&got, "r");
    assert_eq!(got.len(), 3);
    assert_eq!(got[0]["key"], "north");
    assert_eq!(got[0]["doc_count"], 3);
    assert!(
        got[0].get("revenue").is_none(),
        "a plain terms answer carries no children"
    );
}

#[test]
fn a_filter_inside_a_terms_bucket_is_refused_by_name() {
    let f = corpus();
    let err = f
        .try_aggregate(one(
            "by_region",
            Aggregation::Terms {
                field: "region".into(),
                size: 10,
                aggs: one(
                    "big",
                    Aggregation::Filter {
                        query: Box::new(Query::MatchAll),
                        aggs: BTreeMap::new(),
                    },
                ),
            },
        ))
        .expect_err("a refusal, not a wrong answer");
    let message = err.to_string();
    assert!(
        message.contains("by_region") && message.contains("big") && message.contains("filter"),
        "the message should name the aggregation, the child and the kind: {message}"
    );
}

#[test]
fn a_bucket_counts_a_document_once_per_distinct_value() {
    // A sub-aggregation must not change how the parent counts.
    let f = corpus();
    let got = f.aggregate(one(
        "by_rep",
        Aggregation::Terms {
            field: "rep".into(),
            size: 10,
            aggs: one(
                "n",
                Aggregation::ValueCount {
                    field: "amount".into(),
                },
            ),
        },
    ));
    let got = buckets(&got, "by_rep");
    let total: u64 = got.iter().map(|b| b["doc_count"].as_u64().unwrap()).sum();
    assert_eq!(total, 6, "six documents, each in exactly one rep bucket");
    for b in &got {
        // `value_count` answers {"value": n}, not a bare number.
        assert_eq!(
            b["doc_count"], b["n"]["value"],
            "the child saw a different number of documents than its bucket: {b}"
        );
    }
}
