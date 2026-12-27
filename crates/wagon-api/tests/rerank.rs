//! Two-phase ranking, through the engine.
//!
//! The thing worth testing is not that the second phase reorders -- it is
//! what the window costs. A phase split that silently drops the document the
//! expensive expression would have ranked first is the failure mode, and it
//! is invisible unless a test deliberately sets a window too small and
//! asserts the loss.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::search::Rerank;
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

/// Twenty documents whose text relevance runs opposite to their `quality`:
/// document 0 matches best and is worst, document 19 the other way round. A
/// second phase that works must be able to pull 19 to the front, and a window
/// that is too small must fail to.
fn corpus() -> Fixture {
    corpus_with_shards(1)
}

fn corpus_with_shards(shards: usize) -> Fixture {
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
                FieldDef {
                    fast: false,
                    ..field(
                        "body",
                        FieldType::Text {
                            analyzer: "standard".into(),
                            search_as_you_type: false,
                            positions: true,
                        },
                    )
                },
                field("quality", FieldType::F64),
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
    for n in 0..20u32 {
        // More repetitions of the term means a higher first-phase score.
        let body = std::iter::repeat_n("wagon", (20 - n) as usize)
            .collect::<Vec<_>>()
            .join(" ");
        f.write(&n.to_string(), &body, f64::from(n));
    }
    f
}

impl Fixture {
    fn write(&self, id: &str, body: &str, quality: f64) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("body".into(), Value::Str(body.into()));
        fields.insert("quality".into(), Value::F64(quality));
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
        self.engine.refresh("docs").expect("refresh");
    }

    fn search(&self, size: usize, from: usize, rerank: Option<Rerank>) -> Vec<String> {
        self.try_search(size, from, rerank)
            .unwrap_or_else(|e| panic!("search: {e}"))
    }

    fn try_search(
        &self,
        size: usize,
        from: usize,
        rerank: Option<Rerank>,
    ) -> wagon_core::Result<Vec<String>> {
        let req = SearchRequest {
            index: "docs".into(),
            query: Query::Match {
                field: "body".into(),
                text: "wagon".into(),
                operator: None,
                fuzziness: None,
                boost: None,
                minimum_should_match: None,
                options: Default::default(),
            },
            from,
            size,
            sort: Vec::new(),
            collapse: None,
            aggs: Default::default(),
            source: Vec::new(),
            source_exclude: Vec::new(),
            params: Default::default(),
            rerank,
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            highlight: None,
            search_after: Vec::new(),
            post_filter: None,
        };
        Ok(self
            .engine
            .search(&req, None)?
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect())
    }
}

fn rerank(expr: &str, window: usize) -> Option<Rerank> {
    Some(Rerank {
        expr: expr.into(),
        window,
    })
}

#[test]
fn the_first_phase_ranks_by_relevance() {
    let f = corpus();
    let got = f.search(3, 0, None);
    assert_eq!(got, vec!["0", "1", "2"], "most repetitions first");
}

#[test]
fn a_second_phase_reorders_the_window() {
    let f = corpus();
    // A window wide enough to hold every document, so the second phase has
    // the whole match set and its answer is the exact one.
    let got = f.search(3, 0, rerank("field(\"quality\")", 20));
    assert_eq!(
        got,
        vec!["19", "18", "17"],
        "the second phase should invert the first entirely"
    );
}

#[test]
fn the_window_is_the_cost_and_the_test_shows_it() {
    // THE point of this file. A window of 5 sees only documents 0..4, so the
    // best document by `quality` -- 19 -- is already gone, and the answer is
    // the best of a bad window rather than the best overall. Nothing in the
    // response says so, which is exactly why it is documented and tested.
    let f = corpus();
    let narrow = f.search(3, 0, rerank("field(\"quality\")", 5));
    assert_eq!(
        narrow,
        vec!["4", "3", "2"],
        "a narrow window cannot recover what the first phase discarded"
    );

    let wide = f.search(3, 0, rerank("field(\"quality\")", 20));
    assert_ne!(
        narrow, wide,
        "if these agreed, the window would not be doing anything"
    );
}

#[test]
fn the_second_phase_can_refine_rather_than_replace() {
    // `score()` is the first phase's score, so an expression can combine the
    // two rather than throwing relevance away.
    let f = corpus();
    let got = f.search(20, 0, rerank("score() * field(\"quality\")", 20));
    // Document 0 has quality 0, so whatever its relevance it scores zero and
    // sinks; document 19 has the most quality and the least relevance.
    assert_eq!(got.len(), 20);
    assert_eq!(got.last().map(String::as_str), Some("0"), "quality 0 sinks");
    assert_ne!(
        got.first().map(String::as_str),
        Some("0"),
        "relevance alone no longer decides"
    );
}

#[test]
fn paging_happens_after_the_reorder() {
    let f = corpus();
    let first = f.search(3, 0, rerank("field(\"quality\")", 20));
    let second = f.search(3, 3, rerank("field(\"quality\")", 20));
    assert_eq!(first, vec!["19", "18", "17"]);
    assert_eq!(
        second,
        vec!["16", "15", "14"],
        "the second page must continue the reordered list, not the original"
    );
}

#[test]
fn a_window_smaller_than_the_page_is_raised_to_it() {
    // Otherwise the second phase could not fill the page it was asked for.
    let f = corpus();
    let got = f.search(5, 0, rerank("field(\"quality\")", 1));
    assert_eq!(got.len(), 5, "a page of five came back: {got:?}");
}

#[test]
fn a_broken_expression_is_refused_rather_than_ignored() {
    let f = corpus();
    let err = f
        .try_search(3, 0, rerank("field(\"quality\" *", 20))
        .expect_err("a refusal");
    assert!(
        !err.to_string().is_empty(),
        "the refusal should say what is wrong"
    );
}

#[test]
fn a_sharded_index_pages_the_reordered_list_once() {
    // Each shard reranks its own window and the coordinator merges. The
    // paging must happen once, globally, not once per shard: a shard that
    // applied `from` itself would skip a different three documents on each
    // of them and the second page would be wrong in a way that still looks
    // like a page.
    let f = corpus_with_shards(4);

    let first = f.search(3, 0, rerank("field(\"quality\")", 20));
    assert_eq!(
        first,
        vec!["19", "18", "17"],
        "the global best three, across shards"
    );

    let second = f.search(3, 3, rerank("field(\"quality\")", 20));
    assert_eq!(
        second,
        vec!["16", "15", "14"],
        "the second page continues the global order"
    );

    // And the whole list, to be sure nothing was dropped or doubled.
    let all = f.search(20, 0, rerank("field(\"quality\")", 20));
    let expected: Vec<String> = (0..20u32).rev().map(|n| n.to_string()).collect();
    assert_eq!(all, expected, "every document, in quality order");
}
