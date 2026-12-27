//! Can several indices be scored as if they were one?
//!
//! Splitting an index into shards is only worth considering if the scores
//! survive it. BM25 weights a term by how rare it is, and rarity is measured
//! against a document collection -- so the same query over the same documents,
//! split four ways, scores them differently, because each shard thinks its own
//! quarter is the whole world. That is why a sharded engine's absolute scores
//! differ from a single-copy engine's, and why the README says Wagon computes
//! IDF globally.
//!
//! Tantivy 0.26 has a hook for this: `search_with_statistics_provider` takes a
//! `Bm25StatisticsProvider`, so a shard can be told the collection statistics
//! of every shard rather than reading its own. This test checks that the hook
//! does what sharding would need: the same corpus split N ways, scored through
//! a provider that sums across the shards, must produce the same scores as the
//! unsharded index -- and must *not* produce them when each shard scores alone,
//! or the test would pass whether or not the mechanism worked.

use tantivy::collector::TopDocs;
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Searcher, Term};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::Value;
use wagon_index::{IndexOptions, WagonIndex};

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

fn schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "idf".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), text("body")],
        counters: Vec::new(),
        commit_interval_ms: 1_000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

/// Words with deliberately lopsided frequencies, so IDF has something to say.
/// `common` is in most documents and should be worth little; `rare` is in a few
/// and should be worth a lot. If a shard computes IDF over its own quarter, it
/// gets both of those wrong, and differently in each shard.
fn body(i: usize) -> String {
    let mut words: Vec<&str> = Vec::new();
    if i.is_multiple_of(2) {
        words.push("common");
    }
    if i.is_multiple_of(7) {
        words.push("middling");
    }
    if i.is_multiple_of(61) {
        words.push("rare");
    }
    // Filler, so documents differ in length and fieldnorms vary.
    for k in 0..(3 + i % 11) {
        words.push(match (i + k) % 4 {
            0 => "filler",
            1 => "padding",
            2 => "ballast",
            _ => "stuffing",
        });
    }
    words.join(" ")
}

fn doc(i: usize) -> Document {
    Document::new(format!("d{i}"))
        .with("id", Value::Str(format!("d{i}")))
        .with("body", Value::Str(body(i)))
}

fn build(docs: impl Iterator<Item = usize>) -> (tempfile::TempDir, WagonIndex) {
    let dir = tempfile::tempdir().expect("tempdir");
    let index = WagonIndex::open_with(
        dir.path(),
        schema(),
        IndexOptions {
            writer_threads: 1,
            background_commit: false,
            ..IndexOptions::default()
        },
    )
    .expect("open");
    for i in docs {
        index.index_doc(&doc(i)).expect("index_doc");
    }
    index.commit().expect("commit");
    (dir, index)
}

/// The collection statistics of every shard, added up. This is the whole idea:
/// each shard scores its own documents, but against the corpus as a whole.
struct GlobalStats {
    searchers: Vec<Searcher>,
}

impl Bm25StatisticsProvider for GlobalStats {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let mut n = 0u64;
        for s in &self.searchers {
            n += s.total_num_tokens(field)?;
        }
        Ok(n)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        let mut n = 0u64;
        for s in &self.searchers {
            n += s.total_num_docs()?;
        }
        Ok(n)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        let mut n = 0u64;
        for s in &self.searchers {
            n += s.doc_freq(term)?;
        }
        Ok(n)
    }
}

/// `common OR middling OR rare` -- three terms whose IDF differs sharply, so a
/// wrong collection size moves the scores in a way a tolerance will catch.
fn query(body_field: Field) -> BooleanQuery {
    let clauses: Vec<(Occur, Box<dyn Query>)> = ["common", "middling", "rare"]
        .iter()
        .map(|w| {
            let q: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(body_field, w),
                IndexRecordOption::WithFreqs,
            ));
            (Occur::Should, q)
        })
        .collect();
    BooleanQuery::new(clauses)
}

/// Every matching score, highest first. Document identity is not the point
/// here -- the scores are -- and comparing the sorted multiset keeps the test
/// independent of how documents are distributed between shards.
fn sorted_scores(scores: Vec<f32>) -> Vec<f32> {
    let mut s = scores;
    s.sort_by(|a, b| b.partial_cmp(a).expect("no NaN scores"));
    s
}

const N: usize = 4_000;
const SHARDS: usize = 4;

#[test]
fn scoring_several_shards_against_the_whole_corpus_matches_one_index() {
    // One index holding everything: the answer the shards have to reproduce.
    let (_whole_dir, whole) = build(0..N);
    let whole_reader = whole.reader();
    let body_field = whole.fields().field("body").expect("body field");
    let whole_scores = sorted_scores(
        whole_reader
            .searcher()
            .search(&query(body_field), &TopDocs::with_limit(N).order_by_score())
            .expect("search")
            .into_iter()
            .map(|(score, _)| score)
            .collect(),
    );
    assert!(
        whole_scores.len() > 2_000,
        "the query should match most of the corpus, matched {}",
        whole_scores.len()
    );

    // The same documents, split by id the way a shard router would split them.
    let shards: Vec<_> = (0..SHARDS)
        .map(|s| build((0..N).filter(move |i| i % SHARDS == s)))
        .collect();
    let readers: Vec<_> = shards.iter().map(|(_, ix)| ix.reader()).collect();
    let stats = GlobalStats {
        searchers: readers.iter().map(|r| r.searcher().clone()).collect(),
    };

    // Scored against every shard's statistics, then merged.
    let mut global: Vec<f32> = Vec::new();
    for reader in &readers {
        global.extend(
            reader
                .searcher()
                .search_with_statistics_provider(
                    &query(body_field),
                    &TopDocs::with_limit(N).order_by_score(),
                    &stats,
                )
                .expect("sharded search")
                .into_iter()
                .map(|(score, _)| score),
        );
    }
    let global = sorted_scores(global);

    assert_eq!(
        global.len(),
        whole_scores.len(),
        "sharded search matched a different number of documents"
    );
    for (i, (g, w)) in global.iter().zip(whole_scores.iter()).enumerate() {
        assert!(
            (g - w).abs() < 1e-4,
            "score {i} differs: sharded {g} vs whole {w}"
        );
    }

    // And the control: scoring each shard on its own must NOT match, or the
    // assertion above would hold whether or not the statistics provider did
    // anything at all.
    let mut local: Vec<f32> = Vec::new();
    for reader in &readers {
        local.extend(
            reader
                .searcher()
                .search(&query(body_field), &TopDocs::with_limit(N).order_by_score())
                .expect("per-shard search")
                .into_iter()
                .map(|(score, _)| score),
        );
    }
    let local = sorted_scores(local);
    let differing = local
        .iter()
        .zip(whole_scores.iter())
        .filter(|(l, w)| (*l - *w).abs() >= 1e-4)
        .count();
    assert!(
        differing > 0,
        "shards scoring alone produced identical scores, so this test proves nothing"
    );
}
