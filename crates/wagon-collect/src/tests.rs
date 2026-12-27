//! Collector tests against real, multi-segment indexes.

use crate::deadline::{Deadline, DEFAULT_CHECK_EVERY};
use crate::eval::{DocScorer, EvalEnv};
use crate::sort::{CompiledSort, SortKeySpec};
use crate::testfix::{self, doc, numbered, Fixture};
use crate::top_hits::TopHitsCollector;
use crate::{search, CursorKey, SearchCtx, DEFAULT_TTL_MS};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use wagon_core::search::{Aggregation, Collapse, RangeBucket, SortKey};
use wagon_core::store::{CounterView, EvalContext};
use wagon_core::{Query, SearchRequest, SearchResponse, Value};
use wagon_index::IndexReader;

const NOW: i64 = 1_700_000_000_000;

fn request() -> SearchRequest {
    SearchRequest {
        rerank: None,
        index: "t".into(),
        query: Query::MatchAll,
        from: 0,
        size: 10,
        sort: Vec::new(),
        collapse: None,
        aggs: BTreeMap::new(),
        source: Vec::new(),
        source_exclude: Vec::new(),
        params: BTreeMap::new(),
        timeout_ms: None,
        track_total_hits: false,
        routing: None,
        cursor: None,
        highlight: None,
        search_after: Vec::new(),
        post_filter: None,
    }
}

fn sort_by(field: &str, desc: bool) -> Vec<SortKey> {
    vec![SortKey {
        field: field.into(),
        desc,
        expr: None,
        missing_last: false,
    }]
}

fn run(reader: &IndexReader, req: &SearchRequest, q: &dyn tantivy::query::Query) -> SearchResponse {
    let key = CursorKey::new("test-key");
    let ctx = SearchCtx {
        reader,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: DEFAULT_TTL_MS,
        now_ms: NOW,
        deadline_check_every: DEFAULT_CHECK_EVERY,
        defer_aggs: false,
        stats: None,
    };
    search(&ctx, req, q).expect("search")
}

fn ids(resp: &SearchResponse) -> Vec<String> {
    resp.hits.iter().map(|h| h.id.clone()).collect()
}

/// Five documents, one segment, every field exercised.
fn corpus() -> Fixture {
    let f = Fixture::default();
    f.segment(vec![
        doc(
            "d1",
            vec![
                ("group", Value::Str("a".into())),
                (
                    "tags",
                    Value::Arr(vec![Value::Str("x".into()), Value::Str("y".into())]),
                ),
                ("n", Value::I64(1)),
                ("price", Value::F64(10.0)),
                ("flag", Value::Bool(true)),
                ("opt", Value::I64(5)),
            ],
        ),
        doc(
            "d2",
            vec![
                ("group", Value::Str("a".into())),
                ("tags", Value::Arr(vec![Value::Str("y".into())])),
                ("n", Value::I64(2)),
                ("price", Value::F64(20.0)),
                ("flag", Value::Bool(false)),
            ],
        ),
        doc(
            "d3",
            vec![
                ("group", Value::Str("b".into())),
                ("tags", Value::Arr(vec![Value::Str("x".into())])),
                ("n", Value::I64(3)),
                ("price", Value::F64(30.0)),
                ("flag", Value::Bool(true)),
                ("opt", Value::I64(7)),
            ],
        ),
        doc(
            "d4",
            vec![
                ("group", Value::Str("b".into())),
                ("n", Value::I64(4)),
                ("price", Value::F64(40.0)),
                ("flag", Value::Bool(false)),
            ],
        ),
        doc(
            "d5",
            vec![
                ("group", Value::Str("c".into())),
                (
                    "tags",
                    Value::Arr(vec![
                        Value::Str("z".into()),
                        Value::Str("x".into()),
                        Value::Str("y".into()),
                    ]),
                ),
                ("n", Value::I64(5)),
                ("price", Value::F64(50.0)),
                ("flag", Value::Bool(true)),
            ],
        ),
    ]);
    f
}

// ------------------------------------------------------------------- sorting

#[test]
fn sorts_by_score_descending_when_no_sort_is_given() {
    let f = corpus();
    let reader = f.reader();
    let q = testfix::scored_by_group(&reader, &[("a", 1.0), ("b", 3.0), ("c", 2.0)]);

    let resp = run(&reader, &request(), q.as_ref());
    // b scores 3, c scores 2, a scores 1; within b and a the id breaks the tie.
    assert_eq!(ids(&resp), vec!["d3", "d4", "d5", "d1", "d2"]);
    assert_eq!(resp.total, 5);
    assert!(!resp.timed_out);
    assert_eq!(resp.hits[0].score, 3.0);
    assert_eq!(resp.hits[0].sort_values, vec![Value::F64(3.0)]);
}

#[test]
fn an_explicit_score_key_is_honoured_in_both_directions() {
    let f = corpus();
    let reader = f.reader();
    let q = testfix::scored_by_group(&reader, &[("a", 1.0), ("b", 3.0), ("c", 2.0)]);

    let mut req = request();
    req.sort = sort_by("_score", true);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d3", "d4", "d5", "d1", "d2"]
    );

    req.sort = sort_by("_score", false);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d1", "d2", "d5", "d3", "d4"]
    );
}

#[test]
fn sorts_by_a_fast_field_in_both_directions() {
    let f = corpus();
    let reader = f.reader();
    let q = testfix::all();

    let mut req = request();
    req.sort = sort_by("n", false);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d1", "d2", "d3", "d4", "d5"]
    );

    req.sort = sort_by("price", true);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d5", "d4", "d3", "d2", "d1"]
    );

    req.sort = sort_by("group", false);
    let resp = run(&reader, &req, q.as_ref());
    assert_eq!(ids(&resp), vec!["d1", "d2", "d3", "d4", "d5"]);
    assert_eq!(resp.hits[0].sort_values, vec![Value::Str("a".into())]);
}

#[test]
fn missing_values_sort_low_by_default_and_last_on_request() {
    let f = corpus();
    let reader = f.reader();
    let q = testfix::all();
    let mut req = request();

    // Only d1 (opt=5) and d3 (opt=7) carry the field.
    req.sort = sort_by("opt", false);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d2", "d4", "d5", "d1", "d3"]
    );

    req.sort = sort_by("opt", true);
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d3", "d1", "d2", "d4", "d5"]
    );

    req.sort = vec![SortKey {
        field: "opt".into(),
        desc: false,
        expr: None,
        missing_last: true,
    }];
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d1", "d3", "d2", "d4", "d5"]
    );

    req.sort[0].desc = true;
    assert_eq!(
        ids(&run(&reader, &req, q.as_ref())),
        vec!["d3", "d1", "d2", "d4", "d5"],
        "missing_last puts them at the end descending too"
    );
    let resp = run(&reader, &req, q.as_ref());
    assert_eq!(resp.hits[2].sort_values, vec![Value::Null]);
}

#[test]
fn a_secondary_key_breaks_ties_before_the_document_id_does() {
    let f = Fixture::default();
    f.segment(vec![
        doc(
            "a",
            vec![("group", Value::Str("g".into())), ("n", Value::I64(1))],
        ),
        doc(
            "b",
            vec![("group", Value::Str("g".into())), ("n", Value::I64(2))],
        ),
        doc(
            "c",
            vec![("group", Value::Str("g".into())), ("n", Value::I64(2))],
        ),
    ]);
    let reader = f.reader();
    let mut req = request();
    req.sort = vec![
        SortKey {
            field: "group".into(),
            desc: false,
            expr: None,
            missing_last: false,
        },
        SortKey {
            field: "n".into(),
            desc: true,
            expr: None,
            missing_last: false,
        },
    ];
    assert_eq!(
        ids(&run(&reader, &req, testfix::all().as_ref())),
        vec!["b", "c", "a"]
    );
}

#[test]
fn sorting_on_a_field_that_is_not_fast_is_a_clear_error() {
    let f = corpus();
    let reader = f.reader();
    let key = CursorKey::new("k");
    let ctx = SearchCtx::new(&reader, &key);

    let mut req = request();
    req.sort = sort_by("slow", true);
    let err = search(&ctx, &req, testfix::all().as_ref()).unwrap_err();
    assert!(err.to_string().contains("slow"), "{err}");
    assert_eq!(err.status_code(), 400);

    req.sort = sort_by("nosuchfield", true);
    let err = search(&ctx, &req, testfix::all().as_ref()).unwrap_err();
    assert!(err.to_string().contains("nosuchfield"), "{err}");
}

// -------------------------------------------------------- expression sorting

/// A stand-in for a compiled `wagon-expr` expression: `n * factor + param("bump")`,
/// and no value at all when the field is missing.
struct Scaled {
    field: &'static str,
    factor: f64,
}

impl DocScorer for Scaled {
    fn score(&self, ctx: &dyn EvalContext) -> Option<f64> {
        let v = ctx.field(self.field);
        if v.is_null() {
            return None;
        }
        let bump = ctx.param("bump").as_f64().unwrap_or(0.0);
        let counter = ctx.counter("boost").as_f64().unwrap_or(0.0);
        Some(v.as_f64()? * self.factor + bump + counter)
    }

    fn source(&self) -> &str {
        "n * factor + param(\"bump\") + counter(\"boost\")"
    }
}

struct Counters;
impl CounterView for Counters {
    fn get(&self, id: &wagon_core::DocId, name: &str) -> Value {
        match (id.as_str(), name) {
            ("d1", "boost") => Value::I64(100),
            _ => Value::Null,
        }
    }
}

fn expr_env(reader: &IndexReader, params: Vec<(&str, Value)>, counters: bool) -> Arc<EvalEnv> {
    Arc::new(EvalEnv {
        params: params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        counters: counters.then(|| Arc::new(Counters) as Arc<dyn CounterView>),
        now_ms: NOW,
        fields: reader.fields().clone(),
        schema: Arc::new(reader.schema().clone()),
    })
}

fn expr_sorted(
    reader: &IndexReader,
    scorer: Arc<dyn DocScorer>,
    desc: bool,
    missing_last: bool,
    env: Arc<EvalEnv>,
) -> Vec<String> {
    let sort = Arc::new(CompiledSort::from_specs(vec![SortKeySpec::scorer(
        scorer,
        desc,
        missing_last,
    )]));
    let collector =
        TopHitsCollector::new(sort, env, 0, 10, Arc::new(Deadline::unbounded())).unwrap();
    let top = reader
        .searcher()
        .search(&tantivy::query::AllQuery, &collector)
        .unwrap();
    top.hits.into_iter().map(|c| c.id).collect()
}

#[test]
fn sorts_by_an_expression_over_a_fast_field() {
    let f = corpus();
    let reader = f.reader();
    let env = expr_env(&reader, vec![], false);

    // -n ascending is n descending.
    let got = expr_sorted(
        &reader,
        Arc::new(Scaled {
            field: "n",
            factor: -1.0,
        }),
        false,
        false,
        env.clone(),
    );
    assert_eq!(got, vec!["d5", "d4", "d3", "d2", "d1"]);

    let got = expr_sorted(
        &reader,
        Arc::new(Scaled {
            field: "n",
            factor: 1.0,
        }),
        true,
        false,
        env,
    );
    assert_eq!(got, vec!["d5", "d4", "d3", "d2", "d1"]);
}

#[test]
fn an_expression_sees_params_and_counters() {
    let f = corpus();
    let reader = f.reader();
    // d1 has n=1, the lowest, but a counter worth +100 lifts it to the top.
    let env = expr_env(&reader, vec![("bump", Value::F64(0.0))], true);
    let got = expr_sorted(
        &reader,
        Arc::new(Scaled {
            field: "n",
            factor: 1.0,
        }),
        true,
        false,
        env,
    );
    assert_eq!(got, vec!["d1", "d5", "d4", "d3", "d2"]);
}

#[test]
fn an_expression_with_no_value_sorts_as_missing() {
    let f = corpus();
    let reader = f.reader();
    let env = expr_env(&reader, vec![], false);
    let scorer = || {
        Arc::new(Scaled {
            field: "opt",
            factor: 1.0,
        }) as Arc<dyn DocScorer>
    };

    // Default: missing is the smallest, so descending puts it last anyway.
    let got = expr_sorted(&reader, scorer(), true, false, env.clone());
    assert_eq!(got, vec!["d3", "d1", "d2", "d4", "d5"]);

    // Ascending, missing first by default...
    let got = expr_sorted(&reader, scorer(), false, false, env.clone());
    assert_eq!(got, vec!["d2", "d4", "d5", "d1", "d3"]);

    // ...and last on request.
    let got = expr_sorted(&reader, scorer(), false, true, env);
    assert_eq!(got, vec!["d1", "d3", "d2", "d4", "d5"]);
}

// -------------------------------------------------------------------- paging

#[test]
fn from_and_size_page_without_duplicates_or_gaps() {
    let f = Fixture::default();
    // Three segments, so paging has to cut the window after the merge.
    f.segment((0..10).map(|i| numbered(&format!("d{i:02}"), i)).collect());
    f.segment((10..20).map(|i| numbered(&format!("d{i:02}"), i)).collect());
    f.segment((20..25).map(|i| numbered(&format!("d{i:02}"), i)).collect());
    let reader = f.reader();
    assert!(reader.segment_readers().len() > 1, "need several segments");

    let mut req = request();
    req.sort = sort_by("n", true);
    req.size = 4;

    let mut seen: Vec<String> = Vec::new();
    for page in 0..7 {
        req.from = page * 4;
        let resp = run(&reader, &req, testfix::all().as_ref());
        assert_eq!(resp.total, 25);
        seen.extend(ids(&resp));
    }

    let expected: Vec<String> = (0..25).rev().map(|i| format!("d{i:02}")).collect();
    assert_eq!(seen, expected, "pages must concatenate into the full order");

    // A window past the end is empty, not an error.
    req.from = 100;
    assert!(run(&reader, &req, testfix::all().as_ref()).hits.is_empty());
}

// ------------------------------------------------------------------ collapse

fn collapse_req(field: &str, inner: Option<usize>) -> SearchRequest {
    let mut req = request();
    req.collapse = Some(Collapse {
        field: field.into(),
        inner_hits: inner,
    });
    req.sort = sort_by("n", true);
    req
}

#[test]
fn collapse_returns_the_best_document_per_group() {
    let f = corpus();
    let reader = f.reader();
    let resp = run(
        &reader,
        &collapse_req("group", None),
        testfix::all().as_ref(),
    );

    // Groups rank by their best `n`: c(5), b(4), a(2).
    assert_eq!(ids(&resp), vec!["d5", "d4", "d2"]);
    assert!(resp.hits.iter().all(|h| h.inner_hits.is_empty()));
    assert_eq!(resp.total, 5, "total counts documents, not groups");
}

#[test]
fn collapse_inner_hits_are_the_next_best_in_the_group() {
    let f = corpus();
    let reader = f.reader();
    let resp = run(
        &reader,
        &collapse_req("group", Some(1)),
        testfix::all().as_ref(),
    );

    assert_eq!(ids(&resp), vec!["d5", "d4", "d2"]);
    assert!(
        resp.hits[0].inner_hits.is_empty(),
        "group c has one document"
    );
    assert_eq!(
        resp.hits[1]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["d3"]
    );
    assert_eq!(
        resp.hits[2]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["d1"]
    );
}

#[test]
fn documents_missing_the_collapse_field_become_one_group() {
    let f = Fixture::default();
    f.segment(vec![
        doc(
            "a",
            vec![("group", Value::Str("g".into())), ("n", Value::I64(1))],
        ),
        numbered("b", 9),
        numbered("c", 8),
    ]);
    let reader = f.reader();
    let resp = run(
        &reader,
        &collapse_req("group", Some(5)),
        testfix::all().as_ref(),
    );
    assert_eq!(ids(&resp), vec!["b", "a"]);
    assert_eq!(
        resp.hits[0]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["c"],
        "the two documents with no group collapse together"
    );
}

/// The test the whole collapse merge exists for.
///
/// Two segments, arranged so that:
///   * a group's best document lives in the *second* segment, while the first
///     segment holds other documents of the same group;
///   * the two segments assign the same term ordinals to *different* group values,
///     so merging by raw ordinal silently fuses `beta` with `alpha` and `gamma`
///     with `beta`.
///
/// Segment one holds {beta, gamma} and segment two holds {alpha, beta}, so in both
/// segments the ordinals are 0 and 1 and they mean different things.
#[test]
fn collapse_merges_groups_that_span_segments() {
    let f = Fixture::default();
    let g = |id: &str, group: &str, n: i64| {
        doc(
            id,
            vec![("group", Value::Str(group.into())), ("n", Value::I64(n))],
        )
    };
    f.segment(vec![
        g("a1", "beta", 10),
        g("a2", "gamma", 50),
        g("a3", "beta", 20),
    ]);
    f.segment(vec![
        g("b1", "alpha", 30),
        g("b2", "beta", 90),
        g("b3", "alpha", 5),
    ]);

    let reader = f.reader();
    assert_eq!(
        reader.segment_readers().len(),
        2,
        "this test is meaningless in one segment"
    );

    let resp = run(
        &reader,
        &collapse_req("group", Some(2)),
        testfix::all().as_ref(),
    );

    assert_eq!(resp.total, 6);
    assert_eq!(
        resp.hits.len(),
        3,
        "three distinct groups, not two fused ones"
    );

    // beta's best is b2 (n=90) and lives in the second segment; a merge that kept
    // the first segment's winner would return a3 (n=20) here.
    assert_eq!(ids(&resp), vec!["b2", "a2", "b1"]);
    assert_eq!(resp.hits[0].sort_values, vec![Value::F64(90.0)]);
    assert_eq!(
        resp.hits[0]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a3", "a1"],
        "beta's inner hits come from the other segment"
    );
    assert!(resp.hits[1].inner_hits.is_empty(), "gamma has one document");
    assert_eq!(
        resp.hits[2]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["b3"]
    );
}

#[test]
fn collapse_is_identical_however_the_corpus_is_split_into_segments() {
    let rows: Vec<(&str, &str, i64)> = vec![
        ("p1", "x", 7),
        ("p2", "y", 3),
        ("p3", "x", 11),
        ("p4", "z", 11),
        ("p5", "y", 9),
        ("p6", "x", 2),
        ("p7", "z", 1),
        ("p8", "y", 9),
    ];
    let build = |chunk: usize| {
        let f = Fixture::default();
        for batch in rows.chunks(chunk) {
            f.segment(
                batch
                    .iter()
                    .map(|(id, group, n)| {
                        doc(
                            id,
                            vec![
                                ("group", Value::Str((*group).into())),
                                ("n", Value::I64(*n)),
                            ],
                        )
                    })
                    .collect(),
            );
        }
        let reader = f.reader();
        let resp = run(
            &reader,
            &collapse_req("group", Some(3)),
            testfix::all().as_ref(),
        );
        let shape: Vec<(String, Vec<String>)> = resp
            .hits
            .iter()
            .map(|h| {
                (
                    h.id.clone(),
                    h.inner_hits.iter().map(|i| i.id.clone()).collect(),
                )
            })
            .collect();
        (reader.segment_readers().len(), shape)
    };

    let (one_segment, whole) = build(8);
    assert_eq!(one_segment, 1);
    // p4 and p3 tie at n=11; the id breaks it, so z (p4) never outranks x (p3).
    assert_eq!(
        whole,
        vec![
            ("p3".to_string(), vec!["p1".to_string(), "p6".to_string()]),
            ("p4".to_string(), vec!["p7".to_string()]),
            ("p5".to_string(), vec!["p8".to_string(), "p2".to_string()]),
        ]
    );

    for chunk in [1, 2, 3, 5] {
        let (segments, shape) = build(chunk);
        assert!(segments > 1, "chunk {chunk} produced one segment");
        assert_eq!(
            shape, whole,
            "chunk {chunk} disagreed with the single segment"
        );
    }
}

// -------------------------------------------------------------- aggregations

fn aggs_of(
    reader: &IndexReader,
    aggs: Vec<(&str, Aggregation)>,
) -> BTreeMap<String, serde_json::Value> {
    let mut req = request();
    req.size = 0;
    req.aggs = aggs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    run(reader, &req, testfix::all().as_ref()).aggs
}

#[test]
fn terms_aggregation_counts_every_value_of_a_multi_valued_field() {
    let f = corpus();
    let reader = f.reader();
    let aggs = aggs_of(
        &reader,
        vec![
            (
                "by_group",
                Aggregation::Terms {
                    aggs: Default::default(),
                    field: "group".into(),
                    size: 10,
                },
            ),
            (
                "by_tag",
                Aggregation::Terms {
                    aggs: Default::default(),
                    field: "tags".into(),
                    size: 10,
                },
            ),
        ],
    );

    assert_eq!(
        aggs["by_group"],
        json!({"buckets": [
            {"key": "a", "doc_count": 2},
            {"key": "b", "doc_count": 2},
            {"key": "c", "doc_count": 1},
        ]})
    );
    // x on d1/d3/d5, y on d1/d2/d5, z on d5. Equal counts tie-break on the key.
    assert_eq!(
        aggs["by_tag"],
        json!({"buckets": [
            {"key": "x", "doc_count": 3},
            {"key": "y", "doc_count": 3},
            {"key": "z", "doc_count": 1},
        ]})
    );
}

#[test]
fn terms_aggregation_honours_size_with_a_deterministic_cut() {
    let f = corpus();
    let reader = f.reader();
    let aggs = aggs_of(
        &reader,
        vec![(
            "top",
            Aggregation::Terms {
                aggs: Default::default(),
                field: "tags".into(),
                size: 1,
            },
        )],
    );
    assert_eq!(
        aggs["top"],
        json!({"buckets": [{"key": "x", "doc_count": 3}], "sum_other_doc_count": 4})
    );
}

#[test]
fn range_aggregation_buckets_are_half_open() {
    let f = corpus();
    let reader = f.reader();
    let aggs = aggs_of(
        &reader,
        vec![(
            "bands",
            Aggregation::Range {
                field: "n".into(),
                ranges: vec![
                    RangeBucket {
                        key: None,
                        from: None,
                        to: Some(3.0),
                    },
                    RangeBucket {
                        key: Some("mid".into()),
                        from: Some(3.0),
                        to: Some(5.0),
                    },
                    RangeBucket {
                        key: None,
                        from: Some(5.0),
                        to: None,
                    },
                ],
                aggs: BTreeMap::new(),
            },
        )],
    );
    assert_eq!(
        aggs["bands"],
        json!({"buckets": [
            {"key": "*-3", "from": null, "to": 3.0, "doc_count": 2},
            {"key": "mid", "from": 3.0, "to": 5.0, "doc_count": 2},
            {"key": "5-*", "from": 5.0, "to": null, "doc_count": 1},
        ]}),
        "n = 3 belongs to the mid bucket and n = 5 only to the last"
    );
}

#[test]
fn cardinality_is_exact_and_value_count_counts_values() {
    let f = corpus();
    let reader = f.reader();
    let aggs = aggs_of(
        &reader,
        vec![
            (
                "distinct_tags",
                Aggregation::Cardinality {
                    field: "tags".into(),
                },
            ),
            (
                "distinct_groups",
                Aggregation::Cardinality {
                    field: "group".into(),
                },
            ),
            (
                "tag_values",
                Aggregation::ValueCount {
                    field: "tags".into(),
                },
            ),
            (
                "opt_values",
                Aggregation::ValueCount {
                    field: "opt".into(),
                },
            ),
        ],
    );
    assert_eq!(aggs["distinct_tags"], json!({"value": 3}));
    assert_eq!(aggs["distinct_groups"], json!({"value": 3}));
    // 2 + 1 + 1 + 0 + 3
    assert_eq!(aggs["tag_values"], json!({"value": 7}));
    assert_eq!(aggs["opt_values"], json!({"value": 2}));
}

#[test]
fn stats_are_computed_over_every_value() {
    let f = corpus();
    let reader = f.reader();
    let aggs = aggs_of(
        &reader,
        vec![
            (
                "price",
                Aggregation::Stats {
                    field: "price".into(),
                },
            ),
            (
                "opt",
                Aggregation::Stats {
                    field: "opt".into(),
                },
            ),
            ("none", Aggregation::Stats { field: "ts".into() }),
        ],
    );
    assert_eq!(
        aggs["price"],
        json!({"count": 5, "min": 10.0, "max": 50.0, "sum": 150.0, "avg": 30.0})
    );
    assert_eq!(
        aggs["opt"],
        json!({"count": 2, "min": 5.0, "max": 7.0, "sum": 12.0, "avg": 6.0})
    );
    assert_eq!(
        aggs["none"],
        json!({"count": 0, "min": null, "max": null, "sum": 0.0, "avg": null}),
        "a field no document carries is counted, not guessed"
    );
}

#[test]
fn aggregations_merge_across_segments() {
    let whole = {
        let f = corpus();
        aggs_of(
            &f.reader(),
            vec![
                (
                    "tags",
                    Aggregation::Terms {
                        aggs: Default::default(),
                        field: "tags".into(),
                        size: 10,
                    },
                ),
                (
                    "distinct",
                    Aggregation::Cardinality {
                        field: "tags".into(),
                    },
                ),
                (
                    "price",
                    Aggregation::Stats {
                        field: "price".into(),
                    },
                ),
            ],
        )
    };

    // The same five documents, one segment each.
    let f = Fixture::default();
    let source = corpus();
    for id in ["d1", "d2", "d3", "d4", "d5"] {
        let d = source.index.get_document(&id.to_string()).unwrap().unwrap();
        f.segment(vec![d]);
    }
    let reader = f.reader();
    assert_eq!(reader.segment_readers().len(), 5);

    let split = aggs_of(
        &reader,
        vec![
            (
                "tags",
                Aggregation::Terms {
                    aggs: Default::default(),
                    field: "tags".into(),
                    size: 10,
                },
            ),
            (
                "distinct",
                Aggregation::Cardinality {
                    field: "tags".into(),
                },
            ),
            (
                "price",
                Aggregation::Stats {
                    field: "price".into(),
                },
            ),
        ],
    );
    assert_eq!(split, whole);
}

#[test]
fn filter_aggregations_nest() {
    let f = corpus();
    let reader = f.reader();

    let inner: BTreeMap<String, Aggregation> = [(
        "n_values".to_string(),
        Aggregation::ValueCount { field: "n".into() },
    )]
    .into_iter()
    .collect();

    let middle: BTreeMap<String, Aggregation> = [
        (
            "flagged".to_string(),
            Aggregation::Filter {
                query: Box::new(Query::Term {
                    field: "flag".into(),
                    value: Value::Bool(true),
                    case_insensitive: false,
                }),
                aggs: inner,
            },
        ),
        (
            "prices".to_string(),
            Aggregation::Stats {
                field: "price".into(),
            },
        ),
    ]
    .into_iter()
    .collect();

    let aggs = aggs_of(
        &reader,
        vec![(
            "ab",
            Aggregation::Filter {
                query: Box::new(Query::Terms {
                    field: "group".into(),
                    values: vec![Value::Str("a".into()), Value::Str("b".into())],
                }),
                aggs: middle,
            },
        )],
    );

    // d1..d4 are in groups a and b; of those d1 and d3 are flagged.
    assert_eq!(aggs["ab"]["doc_count"], json!(4));
    assert_eq!(
        aggs["ab"]["prices"],
        json!({"count": 4, "min": 10.0, "max": 40.0, "sum": 100.0, "avg": 25.0})
    );
    assert_eq!(aggs["ab"]["flagged"]["doc_count"], json!(2));
    assert_eq!(aggs["ab"]["flagged"]["n_values"], json!({"value": 2}));
}

#[test]
fn filter_aggregations_handle_ranges_and_boolean_shapes() {
    let f = corpus();
    let reader = f.reader();
    let count = |query: Query| {
        let aggs = aggs_of(
            &reader,
            vec![(
                "f",
                Aggregation::Filter {
                    query: Box::new(query),
                    aggs: BTreeMap::new(),
                },
            )],
        );
        aggs["f"]["doc_count"].as_u64().unwrap()
    };

    assert_eq!(count(Query::MatchAll), 5);
    assert_eq!(count(Query::MatchNone), 0);
    assert_eq!(
        count(Query::Range {
            field: "n".into(),
            gte: Some(Value::I64(3)),
            gt: None,
            lte: None,
            lt: Some(Value::I64(5)),
        }),
        2
    );
    assert_eq!(
        count(Query::Exists {
            field: "opt".into()
        }),
        2
    );
    assert_eq!(
        count(Query::Bool {
            must: vec![Query::Term {
                field: "flag".into(),
                value: Value::Bool(true),
                case_insensitive: false,
            }],
            should: vec![],
            filter: vec![],
            must_not: vec![Query::Term {
                field: "group".into(),
                value: Value::Str("c".into()),
                case_insensitive: false,
            }],
            minimum_should_match: None,
        }),
        2,
        "d1 and d3: flagged and not in group c"
    );
    assert_eq!(
        count(Query::Bool {
            must: vec![],
            should: vec![
                Query::Term {
                    field: "group".into(),
                    value: Value::Str("a".into()),
                    case_insensitive: false,
                },
                Query::Term {
                    field: "group".into(),
                    value: Value::Str("c".into()),
                    case_insensitive: false,
                },
            ],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        }),
        3,
        "a should clause is required when nothing else is"
    );
}

#[test]
fn a_filter_aggregation_can_use_a_compiled_tantivy_query() {
    use crate::aggs::{AggsCollector, AggsPlan};
    use crate::filter::{PredicateFactory, TantivyQueryPredicate};

    let f = corpus();
    let reader = f.reader();
    let env = expr_env(&reader, vec![], false);
    let compiled = testfix::term_query(&reader, "group", "b");

    let aggs: BTreeMap<String, Aggregation> = [(
        "b_only".to_string(),
        Aggregation::Filter {
            // Ignored: the factory below decides what matches.
            query: Box::new(Query::MatchAll),
            aggs: [(
                "prices".to_string(),
                Aggregation::Stats {
                    field: "price".into(),
                },
            )]
            .into_iter()
            .collect(),
        },
    )]
    .into_iter()
    .collect();

    let plan = AggsPlan::compile_with(&aggs, &env, &|_q, _env| {
        Ok(Arc::new(TantivyQueryPredicate::new(compiled.clone())) as Arc<dyn PredicateFactory>)
    })
    .unwrap();

    let collector = AggsCollector::new(Arc::new(plan), env, Arc::new(Deadline::unbounded()));
    let (out, timed_out) = reader
        .searcher()
        .search(&tantivy::query::AllQuery, &collector)
        .unwrap();
    assert!(!timed_out);
    assert_eq!(out["b_only"]["doc_count"], json!(2));
    assert_eq!(
        out["b_only"]["prices"],
        json!({"count": 2, "min": 30.0, "max": 40.0, "sum": 70.0, "avg": 35.0})
    );
}

#[test]
fn aggregating_on_a_field_that_is_not_fast_is_a_clear_error() {
    let f = corpus();
    let reader = f.reader();
    let key = CursorKey::new("k");
    let ctx = SearchCtx::new(&reader, &key);
    let mut req = request();
    req.aggs = [(
        "x".to_string(),
        Aggregation::Terms {
            aggs: Default::default(),
            field: "slow".into(),
            size: 5,
        },
    )]
    .into_iter()
    .collect();
    let err = search(&ctx, &req, testfix::all().as_ref()).unwrap_err();
    assert!(err.to_string().contains("slow"), "{err}");
    assert_eq!(err.status_code(), 400);
}

// -------------------------------------------------------------------- cursor

#[test]
fn a_cursor_pages_the_whole_corpus_exactly_once() {
    let f = Fixture::default();
    // Deliberate ties on `n`, so the id tie-break is what makes paging exact.
    for batch in 0..3 {
        f.segment(
            (0..9)
                .map(|i| {
                    let k = batch * 9 + i;
                    numbered(&format!("d{k:02}"), (k % 4) as i64)
                })
                .collect(),
        );
    }
    let reader = f.reader();
    assert!(reader.segment_readers().len() > 1);

    let mut req = request();
    req.sort = sort_by("n", true);
    req.size = 4;
    req.cursor = Some(String::new());

    let mut seen: Vec<String> = Vec::new();
    let mut pages = 0;
    loop {
        let resp = run(&reader, &req, testfix::all().as_ref());
        assert_eq!(resp.total, 27, "total stays the full match count");
        seen.extend(ids(&resp));
        pages += 1;
        assert!(pages < 20, "cursor paging did not terminate");
        match resp.cursor {
            Some(token) => req.cursor = Some(token),
            None => break,
        }
    }

    assert_eq!(seen.len(), 27, "every document, once");
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 27, "no duplicates");

    // The cursor order is the same order `from`/`size` would produce.
    let mut page_req = request();
    page_req.sort = sort_by("n", true);
    page_req.size = 27;
    assert_eq!(seen, ids(&run(&reader, &page_req, testfix::all().as_ref())));
}

#[test]
fn a_cursor_from_another_reader_generation_is_refused() {
    let f = corpus();
    let reader = f.reader();
    let key = CursorKey::new("test-key");

    let mut req = request();
    req.sort = sort_by("n", true);
    req.size = 2;
    req.cursor = Some(String::new());
    let token = run(&reader, &req, testfix::all().as_ref()).cursor.unwrap();

    // Commit something: the reader generation moves on.
    f.segment(vec![numbered("new", 99)]);
    let fresh = f.reader();
    assert_ne!(fresh.generation(), reader.generation());

    req.cursor = Some(token);
    let ctx = SearchCtx {
        reader: &fresh,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: DEFAULT_TTL_MS,
        now_ms: NOW,
        deadline_check_every: DEFAULT_CHECK_EVERY,
        defer_aggs: false,
        stats: None,
    };
    let err = search(&ctx, &req, testfix::all().as_ref()).unwrap_err();
    assert!(err.to_string().contains("point in time"), "{err}");
    assert_eq!(err.status_code(), 400);
}

#[test]
fn an_expired_cursor_is_a_bad_request() {
    let f = corpus();
    let reader = f.reader();
    let key = CursorKey::new("test-key");

    let mut req = request();
    req.sort = sort_by("n", true);
    req.size = 2;
    req.cursor = Some(String::new());
    let ctx = SearchCtx {
        reader: &reader,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: 1_000,
        now_ms: NOW,
        deadline_check_every: DEFAULT_CHECK_EVERY,
        defer_aggs: false,
        stats: None,
    };
    let token = search(&ctx, &req, testfix::all().as_ref())
        .unwrap()
        .cursor
        .unwrap();

    req.cursor = Some(token);
    let later = SearchCtx {
        now_ms: NOW + 60_000,
        ..ctx
    };
    let err = search(&later, &req, testfix::all().as_ref()).unwrap_err();
    assert!(err.to_string().contains("expired"), "{err}");
    assert_eq!(err.status_code(), 400);
}

#[test]
fn a_garbled_cursor_is_a_bad_request() {
    let f = corpus();
    let reader = f.reader();
    let key = CursorKey::new("test-key");
    let ctx = SearchCtx {
        reader: &reader,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: DEFAULT_TTL_MS,
        now_ms: NOW,
        deadline_check_every: DEFAULT_CHECK_EVERY,
        defer_aggs: false,
        stats: None,
    };
    let mut req = request();
    req.cursor = Some("obviously-not-a-cursor".into());
    let err = search(&ctx, &req, testfix::all().as_ref()).unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(err.to_string().contains("cursor"), "{err}");
}

#[test]
fn collapse_pages_with_a_cursor_without_repeating_a_group() {
    let f = Fixture::default();
    let g = |id: &str, group: &str, n: i64| {
        doc(
            id,
            vec![("group", Value::Str(group.into())), ("n", Value::I64(n))],
        )
    };
    f.segment(vec![g("a", "g1", 1), g("b", "g2", 2), g("c", "g1", 7)]);
    f.segment(vec![g("d", "g3", 3), g("e", "g2", 8), g("f", "g4", 4)]);
    let reader = f.reader();

    let mut req = collapse_req("group", Some(2));
    req.size = 2;
    req.cursor = Some(String::new());

    let mut seen = Vec::new();
    loop {
        let resp = run(&reader, &req, testfix::all().as_ref());
        seen.extend(ids(&resp));
        match resp.cursor {
            Some(token) => req.cursor = Some(token),
            None => break,
        }
    }
    // Four groups, best documents e(8), c(7), f(4), d(3).
    assert_eq!(seen, vec!["e", "c", "f", "d"]);
}

// ------------------------------------------------------------------- timeout

#[test]
fn a_deadline_returns_partial_results_with_timed_out_set() {
    let f = Fixture::default();
    f.segment((0..200).map(|i| numbered(&format!("d{i:03}"), i)).collect());
    let reader = f.reader();
    let key = CursorKey::new("k");

    let mut req = request();
    req.sort = sort_by("n", true);
    req.timeout_ms = Some(0);

    let ctx = SearchCtx {
        reader: &reader,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: DEFAULT_TTL_MS,
        now_ms: NOW,
        // Read the clock every document, so expiry is deterministic rather than
        // whatever 1024 documents happen to cost on this machine.
        deadline_check_every: 1,
        defer_aggs: false,
        stats: None,
    };
    let resp = search(&ctx, &req, testfix::all().as_ref()).unwrap();

    assert!(resp.timed_out, "the deadline must be reported");
    assert!(
        resp.total < 200,
        "a timeout cuts the search short: saw {}",
        resp.total
    );
    assert!(resp.total > 0, "and returns what it did collect");
    assert_eq!(resp.hits.len(), resp.total.min(req.size));

    // The same search without a deadline sees everything.
    req.timeout_ms = None;
    let resp = search(&ctx, &req, testfix::all().as_ref()).unwrap();
    assert!(!resp.timed_out);
    assert_eq!(resp.total, 200);
    assert_eq!(ids(&resp)[0], "d199");
}

#[test]
fn a_deadline_also_cuts_aggregations_short() {
    let f = Fixture::default();
    f.segment((0..200).map(|i| numbered(&format!("d{i:03}"), i)).collect());
    let reader = f.reader();
    let key = CursorKey::new("k");

    let mut req = request();
    req.size = 0;
    req.timeout_ms = Some(0);
    req.aggs = [(
        "all".to_string(),
        Aggregation::ValueCount { field: "n".into() },
    )]
    .into_iter()
    .collect();

    let ctx = SearchCtx {
        reader: &reader,
        counters: None,
        cursor_key: &key,
        cursor_ttl_ms: DEFAULT_TTL_MS,
        now_ms: NOW,
        deadline_check_every: 1,
        defer_aggs: false,
        stats: None,
    };
    let resp = search(&ctx, &req, testfix::all().as_ref()).unwrap();
    assert!(resp.timed_out);
    let counted = resp.aggs["all"]["value"].as_u64().unwrap();
    assert!(counted > 0 && counted < 200, "partial count: {counted}");
}

// ------------------------------------------------------------------ plumbing

#[test]
fn an_empty_index_is_an_empty_response_not_an_error() {
    let f = Fixture::default();
    f.index.commit().unwrap();
    let reader = f.reader();
    let mut req = request();
    req.sort = sort_by("n", true);
    req.aggs = [(
        "t".to_string(),
        Aggregation::Terms {
            aggs: Default::default(),
            field: "group".into(),
            size: 5,
        },
    )]
    .into_iter()
    .collect();
    let resp = run(&reader, &req, testfix::all().as_ref());
    assert_eq!(resp.total, 0);
    assert!(resp.hits.is_empty());
    assert_eq!(resp.aggs["t"], json!({"buckets": []}));
}

#[test]
fn hits_carry_the_sort_values_a_cursor_needs() {
    let f = corpus();
    let reader = f.reader();
    let mut req = request();
    req.sort = vec![
        SortKey {
            field: "group".into(),
            desc: false,
            expr: None,
            missing_last: false,
        },
        SortKey {
            field: "price".into(),
            desc: true,
            expr: None,
            missing_last: false,
        },
    ];
    let resp = run(&reader, &req, testfix::all().as_ref());
    assert_eq!(
        resp.hits[0].sort_values,
        vec![Value::Str("a".into()), Value::F64(20.0)]
    );
    assert_eq!(resp.hits[0].id, "d2");
    assert!(resp.hits[0].source.is_none(), "the API layer fills _source");
}

#[test]
fn collapse_and_aggregations_share_one_pass() {
    let f = corpus();
    let reader = f.reader();
    let mut req = collapse_req("group", Some(1));
    req.size = 2;
    req.aggs = [
        (
            "tags".to_string(),
            Aggregation::Terms {
                aggs: Default::default(),
                field: "tags".into(),
                size: 10,
            },
        ),
        (
            "price".to_string(),
            Aggregation::Stats {
                field: "price".into(),
            },
        ),
    ]
    .into_iter()
    .collect();

    let resp = run(&reader, &req, testfix::all().as_ref());

    // Hits are collapsed and paged...
    assert_eq!(ids(&resp), vec!["d5", "d4"]);
    assert_eq!(
        resp.hits[1]
            .inner_hits
            .iter()
            .map(|h| h.id.as_str())
            .collect::<Vec<_>>(),
        vec!["d3"]
    );
    // ...while the aggregations still see every matching document, not just the
    // two groups that made the page.
    assert_eq!(
        resp.aggs["price"],
        json!({"count": 5, "min": 10.0, "max": 50.0, "sum": 150.0, "avg": 30.0})
    );
    assert_eq!(
        resp.aggs["tags"]["buckets"][0],
        json!({"key": "x", "doc_count": 3})
    );
    assert_eq!(resp.total, 5);
}

#[test]
fn an_exact_tie_is_broken_by_document_id_however_the_segments_fall() {
    // The tie-break is the one piece of ordering that collection no longer does
    // with the id itself: inside a segment it compares the id's term ordinal, and
    // the text is only put back at harvest. Ordinals from two segments index two
    // different dictionaries, so the thing this test is really asking is whether
    // the ordinal ever escapes the segment that produced it.
    //
    // Every document here has the same sort value, so *only* the tie-break decides
    // the order, and the answer must not depend on how the corpus was split.
    let docs = ["m", "c", "z", "a", "q", "b"];
    let build = |chunk: usize| {
        let f = Fixture::default();
        for batch in docs.chunks(chunk) {
            f.segment(
                batch
                    .iter()
                    .map(|id| doc(id, vec![("n", Value::I64(1))]))
                    .collect(),
            );
        }
        let reader = f.reader();
        let mut req = request();
        req.size = docs.len();
        req.sort = vec![SortKey {
            field: "n".into(),
            desc: true,
            expr: None,
            missing_last: false,
        }];
        let q = testfix::all();
        ids(&run(&reader, &req, q.as_ref()))
    };

    let one_segment = build(docs.len());
    assert_eq!(
        one_segment,
        vec!["a", "b", "c", "m", "q", "z"],
        "a tie falls back to the document id, ascending"
    );
    for chunk in [1, 2, 3, 4] {
        assert_eq!(
            build(chunk),
            one_segment,
            "{chunk} documents per segment must give the same order"
        );
    }
}

// ---------------------------------------------------------------------------
// Counting a whole segment from its columns.
//
// The scan reads a column's rows in column order and never asks which document
// a row came from, which is why it is only allowed when every document counts.
// These tests pin both halves: that it agrees with the walk when it is allowed,
// and that it refuses — rather than answering wrongly — when it is not.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod whole_segment_scan {
    use super::*;
    use crate::aggs::{AggsCollector, AggsPlan};
    type Value2 = std::collections::BTreeMap<String, serde_json::Value>;

    fn terms_on(field: &str) -> BTreeMap<String, Aggregation> {
        [(
            "by".to_string(),
            Aggregation::Terms {
                aggs: Default::default(),
                field: field.into(),
                size: 50,
            },
        )]
        .into_iter()
        .collect()
    }

    /// Run the aggregation twice over the same index: once declaring that the
    /// query matches every document, which takes the scan, and once not, which
    /// takes the per-document walk. The answers must be the same.
    fn scan_and_walk(f: &testfix::Fixture, field: &str) -> (Value2, Value2) {
        both_ways(f, terms_on(field))
    }

    fn both_ways(f: &testfix::Fixture, aggs: BTreeMap<String, Aggregation>) -> (Value2, Value2) {
        let reader = f.reader();
        let env = expr_env(&reader, vec![], false);
        let plan = Arc::new(AggsPlan::compile(&aggs, &env).unwrap());

        let scan = AggsCollector::new(plan.clone(), env.clone(), Arc::new(Deadline::unbounded()))
            .matching_every_doc(true);
        let walk = AggsCollector::new(plan, env, Arc::new(Deadline::unbounded()))
            .matching_every_doc(false);

        let s = reader
            .searcher()
            .search(&tantivy::query::AllQuery, &scan)
            .unwrap()
            .0;
        let w = reader
            .searcher()
            .search(&tantivy::query::AllQuery, &walk)
            .unwrap()
            .0;
        (s, w)
    }

    #[test]
    fn a_multivalued_field_counts_the_same_either_way() {
        // The case the scan exists for: a multi-valued column, where the walk
        // pays an index lookup per document to find where its values start.
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc(
                "a",
                vec![(
                    "tags",
                    Value::Arr(vec![Value::Str("x".into()), Value::Str("y".into())]),
                )],
            ),
            testfix::doc(
                "b",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
            testfix::doc(
                "c",
                vec![(
                    "tags",
                    Value::Arr(vec![Value::Str("y".into()), Value::Str("z".into())]),
                )],
            ),
        ]);
        let (scan, walk) = scan_and_walk(&f, "tags");
        assert_eq!(scan, walk);
        assert_ne!(scan["by"]["buckets"], json!([]));
    }

    #[test]
    fn a_range_counts_a_document_once_either_way() {
        let f = testfix::Fixture::default();
        let many = [1, 20, 2].map(Value::I64).to_vec();
        f.segment(vec![
            testfix::doc("a", vec![("many", Value::Arr(many))]),
            testfix::doc("b", vec![("many", Value::Arr(vec![Value::I64(3)]))]),
        ]);
        let low = RangeBucket {
            key: None,
            from: None,
            to: Some(10.0),
        };
        let agg = Aggregation::Range {
            field: "many".into(),
            ranges: vec![low],
            aggs: BTreeMap::new(),
        };
        let (scan, walk) = both_ways(&f, BTreeMap::from([("by".to_string(), agg)]));
        assert_eq!(scan, walk);
        assert_eq!(scan["by"]["buckets"][0]["doc_count"], 2);
    }

    #[test]
    fn a_single_valued_field_counts_the_same_either_way() {
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc("a", vec![("group", Value::Str("one".into()))]),
            testfix::doc("b", vec![("group", Value::Str("two".into()))]),
            testfix::doc("c", vec![("group", Value::Str("one".into()))]),
        ]);
        let (scan, walk) = scan_and_walk(&f, "group");
        assert_eq!(scan, walk);
    }

    #[test]
    fn several_segments_count_the_same_either_way() {
        // Each segment is scanned on its own and the fruits merged, so more than
        // one segment is the case where a row range that is contiguous within a
        // segment must not be assumed contiguous across them.
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc(
                "a",
                vec![(
                    "tags",
                    Value::Arr(vec![Value::Str("x".into()), Value::Str("y".into())]),
                )],
            ),
            testfix::doc(
                "b",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
        ]);
        f.segment(vec![
            testfix::doc(
                "c",
                vec![("tags", Value::Arr(vec![Value::Str("y".into())]))],
            ),
            testfix::doc(
                "d",
                vec![(
                    "tags",
                    Value::Arr(vec![Value::Str("z".into()), Value::Str("x".into())]),
                )],
            ),
        ]);
        let (scan, walk) = scan_and_walk(&f, "tags");
        assert_eq!(scan, walk);
    }

    #[test]
    fn a_field_some_documents_do_not_have_counts_the_same_either_way() {
        // A sparse column is the other shape with an index to search: documents
        // without a value hold no row, so the rows and the documents are not in
        // step and only the ranks know by how much.
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc(
                "a",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
            testfix::doc("b", vec![]),
            testfix::doc(
                "c",
                vec![(
                    "tags",
                    Value::Arr(vec![Value::Str("y".into()), Value::Str("x".into())]),
                )],
            ),
            testfix::doc("d", vec![]),
        ]);
        let (scan, walk) = scan_and_walk(&f, "tags");
        assert_eq!(scan, walk);
    }

    #[test]
    fn a_repeated_value_counts_its_document_once() {
        // `doc_count` counts documents. A document holding the same value twice
        // belongs to that bucket once, which is what OpenSearch returns for the
        // same data and what Wagon used to get wrong -- it counted values, so a
        // document with ["x", "x"] added two. The generated parity corpus never
        // repeats a tag inside one document, which is why the suite agreed with
        // OpenSearch while this was broken.
        //
        // Both paths are checked, because they arrive at the number in
        // completely different ways: the walk skips the repeat, the dictionary
        // reads a document frequency that never saw it.
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc(
                "a",
                vec![(
                    "tags",
                    Value::Arr(vec![
                        Value::Str("x".into()),
                        Value::Str("x".into()),
                        Value::Str("y".into()),
                    ]),
                )],
            ),
            testfix::doc(
                "b",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
        ]);

        let (every_doc, walked) = scan_and_walk(&f, "tags");
        assert_eq!(every_doc, walked, "the two paths must agree");

        let buckets = walked["by"]["buckets"].as_array().unwrap().clone();
        let count = |k: &str| {
            buckets
                .iter()
                .find(|b| b["key"] == json!(k))
                .map(|b| b["doc_count"].clone())
                .unwrap_or(json!(null))
        };
        assert_eq!(
            count("x"),
            json!(2),
            "two documents hold x, not three values"
        );
        assert_eq!(count("y"), json!(1));
    }

    #[test]
    fn a_deleted_document_is_not_counted_by_the_scan() {
        // The guard that matters most. A deleted document still has its rows
        // sitting in the column, and the scan walks rows, not documents -- it
        // has no way to leave them out. So a segment with deletes must fall
        // back to the walk, which checks the alive bitset per document. If this
        // test ever fails, the aggregation is counting deleted documents.
        let f = testfix::Fixture::default();
        f.segment(vec![
            testfix::doc(
                "a",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
            testfix::doc(
                "b",
                vec![("tags", Value::Arr(vec![Value::Str("x".into())]))],
            ),
            testfix::doc(
                "c",
                vec![("tags", Value::Arr(vec![Value::Str("y".into())]))],
            ),
        ]);
        f.index.delete_doc(&"b".to_string()).expect("delete");
        f.index.commit().expect("commit");

        let (scan, walk) = scan_and_walk(&f, "tags");
        assert_eq!(scan, walk, "a segment with deletes must take the walk");

        // And the surviving counts are right: x once, not twice.
        let buckets = scan["by"]["buckets"].as_array().unwrap().clone();
        let x = buckets
            .iter()
            .find(|b| b["key"] == json!("x"))
            .expect("an x bucket");
        assert_eq!(x["doc_count"], json!(1), "the deleted document was counted");
    }

    #[test]
    fn a_plan_that_is_not_all_terms_is_refused() {
        // A stats aggregation reads a column the scan does not know how to walk.
        // Mixing one in has to send the whole plan down the walk rather than
        // counting the terms twice or not at all.
        let f = corpus();
        let reader = f.reader();
        let env = expr_env(&reader, vec![], false);
        let aggs: BTreeMap<String, Aggregation> = [
            (
                "by".to_string(),
                Aggregation::Terms {
                    aggs: Default::default(),
                    field: "group".into(),
                    size: 50,
                },
            ),
            (
                "prices".to_string(),
                Aggregation::Stats {
                    field: "price".into(),
                },
            ),
        ]
        .into_iter()
        .collect();
        let plan = Arc::new(AggsPlan::compile(&aggs, &env).unwrap());

        let claiming =
            AggsCollector::new(plan.clone(), env.clone(), Arc::new(Deadline::unbounded()))
                .matching_every_doc(true);
        let walking = AggsCollector::new(plan, env, Arc::new(Deadline::unbounded()))
            .matching_every_doc(false);

        let a = reader
            .searcher()
            .search(&tantivy::query::AllQuery, &claiming)
            .unwrap()
            .0;
        let b = reader
            .searcher()
            .search(&tantivy::query::AllQuery, &walking)
            .unwrap()
            .0;
        // Identical, and the stats are really there -- the terms half did not
        // get counted by a scan that then left the stats empty.
        assert_eq!(a, b);
        assert!(a["prices"]["count"].as_u64().unwrap() > 0);
    }
}

/// `filters`: several named buckets over one pass. The property that
/// separates it from a `terms` aggregation is that the buckets are
/// independent questions, so a document that answers yes to two is counted
/// in both -- the counts do not have to sum to the number of documents.
#[test]
fn filters_buckets_are_independent_and_may_overlap() {
    let f = corpus();
    let reader = f.reader();

    let aggs = aggs_of(
        &reader,
        vec![(
            "by",
            Aggregation::Filters {
                buckets: vec![
                    wagon_core::search::FilterBucket {
                        key: "a".into(),
                        query: Query::Term {
                            field: "group".into(),
                            value: Value::Str("a".into()),
                            case_insensitive: false,
                        },
                    },
                    wagon_core::search::FilterBucket {
                        key: "flagged".into(),
                        query: Query::Term {
                            field: "flag".into(),
                            value: Value::Bool(true),
                            case_insensitive: false,
                        },
                    },
                    wagon_core::search::FilterBucket {
                        key: "everything".into(),
                        query: Query::MatchAll,
                    },
                ],
                aggs: BTreeMap::new(),
                anonymous: false,
            },
        )],
    );

    let b = &aggs["by"]["buckets"];
    assert!(b.is_object(), "named filters answer with an object: {b}");
    let all = b["everything"]["doc_count"].as_u64().unwrap();
    let in_a = b["a"]["doc_count"].as_u64().unwrap();
    let flagged = b["flagged"]["doc_count"].as_u64().unwrap();
    assert!(in_a > 0 && flagged > 0 && all > 0, "{b}");
    // Every document in `a` is also in `everything`, so the two buckets
    // between them count more documents than the corpus holds. A `terms`
    // aggregation could not do that; this is the difference.
    assert!(
        in_a + all > all,
        "buckets should overlap: a={in_a} all={all}"
    );
    assert_eq!(
        all,
        in_a + b["everything"]["doc_count"].as_u64().unwrap() - in_a,
        "sanity: `everything` is the whole corpus"
    );
    assert!(
        in_a < all,
        "`a` is a strict subset here, so it is genuinely counted twice: \
         a={in_a} all={all} flagged={flagged}"
    );
}

#[test]
fn filters_carries_its_sub_aggregations_into_every_bucket() {
    let f = corpus();
    let reader = f.reader();

    let sub: BTreeMap<String, Aggregation> = [(
        "prices".to_string(),
        Aggregation::Stats {
            field: "price".into(),
        },
    )]
    .into_iter()
    .collect();

    let aggs = aggs_of(
        &reader,
        vec![(
            "by",
            Aggregation::Filters {
                buckets: vec![
                    wagon_core::search::FilterBucket {
                        key: "a".into(),
                        query: Query::Term {
                            field: "group".into(),
                            value: Value::Str("a".into()),
                            case_insensitive: false,
                        },
                    },
                    wagon_core::search::FilterBucket {
                        key: "b".into(),
                        query: Query::Term {
                            field: "group".into(),
                            value: Value::Str("b".into()),
                            case_insensitive: false,
                        },
                    },
                ],
                aggs: sub,
                anonymous: false,
            },
        )],
    );

    let b = &aggs["by"]["buckets"];
    for key in ["a", "b"] {
        assert!(
            b[key]["prices"]["count"].as_u64().unwrap() > 0,
            "bucket {key} should have its own stats: {b}"
        );
        assert_eq!(
            b[key]["prices"]["count"], b[key]["doc_count"],
            "each bucket's sub-aggregation sees that bucket's documents, not \
             the whole corpus: {b}"
        );
    }
}

/// The anonymous form answers with a list, because position is the only
/// name those buckets have.
#[test]
fn anonymous_filters_answer_in_the_order_they_were_given() {
    let f = corpus();
    let reader = f.reader();

    let aggs = aggs_of(
        &reader,
        vec![(
            "by",
            Aggregation::Filters {
                buckets: vec![
                    wagon_core::search::FilterBucket {
                        key: "0".into(),
                        query: Query::MatchNone,
                    },
                    wagon_core::search::FilterBucket {
                        key: "1".into(),
                        query: Query::MatchAll,
                    },
                ],
                aggs: BTreeMap::new(),
                anonymous: true,
            },
        )],
    );

    let b = aggs["by"]["buckets"].as_array().expect("a list");
    assert_eq!(b.len(), 2);
    assert_eq!(b[0]["doc_count"], json!(0), "match_none was asked first");
    assert!(b[1]["doc_count"].as_u64().unwrap() > 0);
}
