//! Aggregations over an index with more than one shard.
//!
//! Until now a sharded index refused them outright: the message said that
//! merging aggregations across shards "cannot be done correctly from each
//! shard's finished results", which is true and was the wrong conclusion.
//! Each shard's *finished* result has already been cut to `size`, so a
//! bucket that missed one shard's cut is lost even though it may belong in
//! the global answer -- that is the approximation Elasticsearch ships and
//! documents. What a shard can hand back instead is its uncut fruits, and
//! merging those is exact.
//!
//! So the test is not "aggregations return something". It is that the same
//! documents aggregated over four shards give **byte-identical** results to
//! the same documents in one shard, where the answer is exact by
//! construction. Anything less and the feature is a silent accuracy bug.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::search::Aggregation;
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn field(name: &str, ftype: FieldType) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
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

/// 600 documents over 30 categories, with counts deliberately uneven so the
/// ranking of categories is not something a shard could guess from its own
/// slice.
fn corpus(shards: usize) -> Fixture {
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
            name: "docs".into(),
            id_field: "id".into(),
            fields: vec![
                field("id", FieldType::Keyword { lowercase: false }),
                field("cat", FieldType::Keyword { lowercase: false }),
                field("region", FieldType::Keyword { lowercase: false }),
                field("amount", FieldType::F64),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            commit_interval_ms: 10,
            shards,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");

    let f = Fixture { engine, _dir: dir };
    for n in 0..600u32 {
        // Category counts differ a lot: category 0 is much the largest, and
        // the tail is long enough that a per-shard cut would lose some of it.
        let cat = (n % 30) * u32::from(n % 7 == 0) + (n % 30);
        f.write(
            &n.to_string(),
            &format!("c{}", cat % 30),
            &format!("r{}", n % 4),
            f64::from(n % 50),
        );
    }
    f
}

impl Fixture {
    fn write(&self, id: &str, cat: &str, region: &str, amount: f64) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("cat".into(), Value::Str(cat.into()));
        fields.insert("region".into(), Value::Str(region.into()));
        fields.insert("amount".into(), Value::F64(amount));
        self.engine
            .apply(
                "docs",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
    }

    fn aggregate(
        &self,
        aggs: BTreeMap<String, Aggregation>,
    ) -> BTreeMap<String, serde_json::Value> {
        self.engine.refresh("docs").expect("refresh");
        let req = SearchRequest {
            index: "docs".into(),
            query: Query::MatchAll,
            from: 0,
            size: 0,
            sort: Vec::new(),
            collapse: None,
            aggs,
            source: Vec::new(),
            source_exclude: Vec::new(),
            params: Default::default(),
            rerank: None,
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            highlight: None,
            search_after: Vec::new(),
            post_filter: None,
        };
        self.engine
            .search(&req, None)
            .unwrap_or_else(|e| panic!("aggregate: {e}"))
            .aggs
    }
}

fn terms(field: &str, size: usize) -> Aggregation {
    Aggregation::Terms {
        field: field.into(),
        size,
        aggs: BTreeMap::new(),
    }
}

/// Every aggregation shape, run over one shard and over four, must agree.
fn agrees(name: &str, aggs: BTreeMap<String, Aggregation>) {
    let one = corpus(1).aggregate(aggs.clone());
    let four = corpus(4).aggregate(aggs);
    assert_eq!(
        serde_json::to_string(&four).unwrap(),
        serde_json::to_string(&one).unwrap(),
        "{name}: four shards disagreed with one, so the fan-out is not exact"
    );
    assert!(!one.is_empty(), "{name}: the one-shard answer was empty");
}

#[test]
fn a_terms_aggregation_is_exact_across_shards() {
    // `size` well under the number of categories, which is the case where
    // merging finished per-shard results goes wrong.
    agrees(
        "terms",
        BTreeMap::from([("by_cat".to_string(), terms("cat", 5))]),
    );
}

#[test]
fn the_whole_terms_tail_is_exact_across_shards() {
    agrees(
        "terms, whole tail",
        BTreeMap::from([("by_cat".to_string(), terms("cat", 30))]),
    );
}

#[test]
fn a_stats_aggregation_is_exact_across_shards() {
    agrees(
        "stats",
        BTreeMap::from([(
            "amount".to_string(),
            Aggregation::Stats {
                field: "amount".into(),
            },
        )]),
    );
}

#[test]
fn a_cardinality_aggregation_is_exact_across_shards() {
    agrees(
        "cardinality",
        BTreeMap::from([(
            "cats".to_string(),
            Aggregation::Cardinality {
                field: "cat".into(),
            },
        )]),
    );
}

#[test]
fn sub_aggregations_under_terms_are_exact_across_shards() {
    agrees(
        "terms with a sub-aggregation",
        BTreeMap::from([(
            "by_region".to_string(),
            Aggregation::Terms {
                field: "region".into(),
                size: 4,
                aggs: BTreeMap::from([(
                    "amount".to_string(),
                    Aggregation::Stats {
                        field: "amount".into(),
                    },
                )]),
            },
        )]),
    );
}

#[test]
fn several_aggregations_in_one_request_are_exact_across_shards() {
    agrees(
        "several at once",
        BTreeMap::from([
            ("by_cat".to_string(), terms("cat", 7)),
            ("by_region".to_string(), terms("region", 4)),
            (
                "amount".to_string(),
                Aggregation::Stats {
                    field: "amount".into(),
                },
            ),
        ]),
    );
}

/// A bucket's documents carry their bodies and its total counts all of them.
/// Across shards the bodies were missing; the total was however many documents
/// the collector's buffer happened to hold, on one shard as well.
#[test]
fn top_hits_are_exact_across_shards_and_keep_their_bodies() {
    let aggs = BTreeMap::from([(
        "by_region".to_string(),
        Aggregation::Terms {
            field: "region".into(),
            size: 4,
            aggs: BTreeMap::from([("best".to_string(), Aggregation::TopHits { size: 3 })]),
        },
    )]);
    agrees("top_hits under terms", aggs.clone());

    let out = corpus(4).aggregate(aggs);
    for bucket in out["by_region"]["buckets"].as_array().unwrap() {
        assert_eq!(bucket["doc_count"], 150);
        assert_eq!(bucket["best"]["hits"]["total"]["value"], 150, "{bucket}");
        let hits = bucket["best"]["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 3);
        for hit in hits {
            assert_eq!(hit["_source"]["region"], bucket["key"], "{hit}");
        }
    }
}
